mod checked_slot;

pub(crate) use super::heap_alloc::is_inline_alloc_op;
use super::heap_alloc::{emit_inline_empty_ints, emit_inline_record_new};
use super::heap_reuse::{emit_inline_prepend_int, pack_triple};
use super::string::emit_inline_string_op;
use super::{BudgetVars, ShadowRoots, call_heap};
use crate::sra::RecordAnalysis;
use crate::*;
pub(crate) use checked_slot::CheckedSlotCache;
use checked_slot::{emit_inline_bytes_read, emit_inline_slot_read};

/// Shared inline slot-table lookup and generation/occupied validation for
/// 32-byte `#[repr(C)]` `RecordHeap::Slot` fast paths. Returns `(slot_ptr, slot_layout)`
/// inside a validated block, branching to `slow_block` on any mismatch.
pub(super) fn emit_inline_slot_checked(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    slow_block: Block,
    layout_ok: impl FnOnce(&mut FunctionBuilder<'_>, Value) -> Value,
) -> (Value, Value) {
    let slots_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_slots) as i32,
    );
    let capacity = builder.ins().load(
        types::I32,
        MemFlags::new(),
        context,
        std::mem::offset_of!(ScalarContext, heap_capacity) as i32,
    );
    let slot_idx = builder.ins().ireduce(types::I32, reference);
    let ref_gen_i64 = builder.ins().ushr_imm(reference, 32);
    let ref_gen = builder.ins().ireduce(types::I32, ref_gen_i64);

    let has_slots = builder.ins().icmp_imm(IntCC::NotEqual, slots_ptr, 0);
    let in_bounds = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, slot_idx, capacity);
    let nonzero_gen = builder.ins().icmp_imm(IntCC::NotEqual, ref_gen, 0);
    let c0 = builder.ins().band(has_slots, in_bounds);
    let bounds_ok = builder.ins().band(c0, nonzero_gen);

    let check_slot = builder.create_block();
    let fast_block = builder.create_block();
    builder
        .ins()
        .brif(bounds_ok, check_slot, &[], slow_block, &[]);

    builder.switch_to_block(check_slot);
    let idx_ext = builder.ins().uextend(pointer_type, slot_idx);
    let byte_offset = builder
        .ins()
        .ishl_imm(idx_ext, i64::from(wings_abi::HEAP_SLOT_SHIFT));
    let slot_ptr = builder.ins().iadd(slots_ptr, byte_offset);
    const _: () = {
        assert!(cfg!(target_endian = "little"));
        assert!(wings_abi::HEAP_SLOT_LAYOUT_OFFSET == wings_abi::HEAP_SLOT_GENERATION_OFFSET + 4);
        assert!(wings_abi::HEAP_SLOT_OCCUPIED_OFFSET == wings_abi::HEAP_SLOT_GENERATION_OFFSET + 6);
    };
    let meta = builder.ins().load(
        types::I64,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_GENERATION_OFFSET,
    );
    let slot_gen = builder.ins().ireduce(types::I32, meta);
    let meta_hi = builder.ins().ushr_imm(meta, 32);
    let slot_layout = builder.ins().ireduce(types::I16, meta_hi);
    let occupied_bits = builder.ins().band_imm(meta, 0x00FF_0000_0000_0000);
    let is_occupied = builder.ins().icmp_imm(IntCC::NotEqual, occupied_bits, 0);
    let gen_match = builder.ins().icmp(IntCC::Equal, slot_gen, ref_gen);
    let layout_match = layout_ok(builder, slot_layout);
    let m0 = builder.ins().band(is_occupied, gen_match);
    let slot_ok = builder.ins().band(m0, layout_match);
    builder
        .ins()
        .brif(slot_ok, fast_block, &[], slow_block, &[]);

    builder.switch_to_block(fast_block);
    (slot_ptr, slot_layout)
}

pub(crate) fn emit_fail_none(builder: &mut FunctionBuilder<'_>, exit: Block) -> Value {
    let status = builder
        .ins()
        .iconst(types::I32, i64::from(wings_abi::STATUS_FAILED));
    builder.ins().jump(exit, &[status]);
    let dead = builder.create_block();
    builder.switch_to_block(dead);
    builder.seal_block(dead);
    builder.ins().iconst(types::I64, 0)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_heap_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    function: &Function,
    operation: &Operation,
    index: usize,
    analysis: &RecordAnalysis,
    donor: Option<Value>,
    roots: Option<ShadowRoots>,
    live: &[usize],
    live_after: &[usize],
    registers: &[Value],
    checked_slots: &mut CheckedSlotCache,
    exit: Block,
) -> Value {
    match *operation {
        Operation::ListCursor(part, list, offset) => super::list::emit_cursor(
            builder,
            pointer_type,
            context,
            part,
            registers[list],
            registers[offset],
            exit,
            |builder| {
                builder
                    .ins()
                    .store(MemFlags::new(), registers[offset], output, 0);
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    wings_abi::HEAP_INT_SLICE_AT,
                    registers[list],
                    output,
                    exit,
                )
            },
        ),
        Operation::BytesLen(value)
        | Operation::ByteAt(value, _)
        | Operation::ReadI64Be(value, _) => {
            let (op_code, index_reg, width) = match *operation {
                Operation::BytesLen(_) => (wings_abi::HEAP_BYTES_LEN, None, 0),
                Operation::ByteAt(_, idx) => (wings_abi::HEAP_BYTE_AT, Some(idx), 1),
                Operation::ReadI64Be(_, idx) => (wings_abi::HEAP_READ_I64_BE, Some(idx), 8),
                _ => unreachable!(),
            };
            let index_val = index_reg.map(|idx| registers[idx]);
            emit_inline_bytes_read(
                builder,
                pointer_type,
                context,
                value,
                registers[value],
                index_val,
                width,
                crate::value_flow::guarded_read(function, index),
                checked_slots,
                |builder| {
                    let zero = builder.ins().iconst(types::I64, 0);
                    builder
                        .ins()
                        .store(MemFlags::new(), registers[value], output, 0);
                    builder
                        .ins()
                        .store(MemFlags::new(), index_val.unwrap_or(zero), output, 8);
                    builder.ins().store(MemFlags::new(), zero, output, 16);
                    let argument = if pointer_type == types::I64 {
                        output
                    } else {
                        builder.ins().uextend(types::I64, output)
                    };
                    call_heap(
                        builder,
                        pointer_type,
                        context,
                        budget,
                        heap_signature,
                        op_code,
                        argument,
                        output,
                        exit,
                    )
                },
            )
        }
        Operation::StringLen(_) | Operation::StringAt(_, _) | Operation::EqualStrings(_, _) => {
            emit_inline_string_op(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                output,
                operation,
                roots,
                live,
                registers,
                exit,
            )
        }
        Operation::MapEmpty(flags) => {
            let arg = builder.ins().iconst(types::I64, i64::from(flags));
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                wings_abi::HEAP_MAP_EMPTY,
                arg,
                output,
                exit,
            )
        }
        Operation::MapLen(map) => emit_inline_slot_read(
            builder,
            pointer_type,
            context,
            map,
            registers[map],
            wings_abi::HEAP_LAYOUT_MAP,
            0,
            checked_slots,
            |builder| {
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    wings_abi::HEAP_MAP_LEN,
                    registers[map],
                    output,
                    exit,
                )
            },
        ),
        Operation::Stdlib {
            function: wings_stdlib::Runtime::ByteLen,
            ref arguments,
        } => super::string::emit_inline_string_byte_len(
            builder,
            pointer_type,
            context,
            registers[arguments[0]],
            |builder| {
                let operation = pack_triple(
                    builder, function, index, analysis, live_after, registers, output,
                );
                let argument = if pointer_type == types::I64 {
                    output
                } else {
                    builder.ins().uextend(types::I64, output)
                };
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    operation,
                    argument,
                    output,
                    exit,
                )
            },
        ),
        Operation::FillBytes(_, _)
        | Operation::ReplaceByte(_)
        | Operation::ReplaceI64Be(_)
        | Operation::BytesSlice(_)
        | Operation::ConcatBytes(_, _)
        | Operation::MapContains(_, _)
        | Operation::MapGet(_, _)
        | Operation::MapSet(_)
        | Operation::MapRemove(_, _)
        | Operation::MapKeyAt(_, _)
        | Operation::MapValAt(_, _)
        | Operation::StringFromBytes(_)
        | Operation::StringBytes(_)
        | Operation::StringSlice(_)
        | Operation::Stdlib { .. }
        | Operation::ConcatStrings(_, _)
        | Operation::JsonBool(_)
        | Operation::JsonInt(_)
        | Operation::JsonFloat(_)
        | Operation::JsonStr(_)
        | Operation::JsonArray(_)
        | Operation::JsonRender(_)
        | Operation::JsonLen(_)
        | Operation::JsonKind(_)
        | Operation::JsonKeys(_)
        | Operation::JsonSet(_)
        | Operation::JsonItem(_, _)
        | Operation::JsonPush(_, _) => {
            let operation = pack_triple(
                builder, function, index, analysis, live_after, registers, output,
            );
            let argument = if pointer_type == types::I64 {
                output
            } else {
                builder.ins().uextend(types::I64, output)
            };
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                operation,
                argument,
                output,
                exit,
            )
        }
        Operation::PackBytes { ref arguments, .. }
        | Operation::PackObject(ref arguments)
        | Operation::JsonExtend(ref arguments) => {
            let opcode =
                super::heap_reuse::pack_arguments(builder, operation, arguments, registers, output);
            let argument = if pointer_type == types::I64 {
                output
            } else {
                builder.ins().uextend(types::I64, output)
            };
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                opcode,
                argument,
                output,
                exit,
            )
        }
        Operation::JsonNull
        | Operation::JsonObject
        | Operation::JsonParse { .. }
        | Operation::JsonGet { .. }
        | Operation::JsonAt { .. }
        | Operation::JsonAsStr { .. }
        | Operation::JsonAsInt { .. }
        | Operation::JsonAsFloat { .. }
        | Operation::JsonAsBool { .. } => super::json::emit_json_op(
            builder,
            pointer_type,
            context,
            budget,
            heap_signature,
            output,
            operation,
            registers,
            exit,
        ),
        Operation::RecordNew {
            schema,
            ref arguments,
        } => {
            let slow = |builder: &mut FunctionBuilder<'_>| {
                let identifier = builder.ins().iconst(types::I64, i64::from(schema));
                builder.ins().store(MemFlags::new(), identifier, output, 0);
                for (index, register) in arguments.iter().enumerate() {
                    builder.ins().store(
                        MemFlags::new(),
                        registers[*register],
                        output,
                        ((index + 1) * 8) as i32,
                    );
                }
                let argument = if pointer_type == types::I64 {
                    output
                } else {
                    builder.ins().uextend(types::I64, output)
                };
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    wings_abi::HEAP_RECORD_NEW,
                    argument,
                    output,
                    exit,
                )
            };
            if is_inline_alloc_op(function, operation) {
                emit_inline_record_new(
                    builder,
                    pointer_type,
                    context,
                    function,
                    schema,
                    arguments,
                    donor,
                    roots,
                    live,
                    registers,
                    slow,
                )
            } else {
                slow(builder)
            }
        }
        Operation::RecordField { value, field } => {
            let wings_abi::ValueType::RecordRef(schema) = function.instructions[value].ty else {
                unreachable!("validated record")
            };
            let slow = |builder: &mut FunctionBuilder<'_>| {
                let identifier = builder.ins().iconst(types::I64, i64::from(schema));
                let index = builder.ins().iconst(types::I64, field as i64);
                builder.ins().store(MemFlags::new(), identifier, output, 0);
                builder
                    .ins()
                    .store(MemFlags::new(), registers[value], output, 8);
                builder.ins().store(MemFlags::new(), index, output, 16);
                let argument = if pointer_type == types::I64 {
                    output
                } else {
                    builder.ins().uextend(types::I64, output)
                };
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    wings_abi::HEAP_RECORD_FIELD,
                    argument,
                    output,
                    exit,
                )
            };
            if field < wings_abi::HEAP_SLOT_INLINE_FIELDS {
                emit_inline_slot_read(
                    builder,
                    pointer_type,
                    context,
                    value,
                    registers[value],
                    wings_abi::HEAP_LAYOUT_NAMED_BASE + schema,
                    field,
                    checked_slots,
                    slow,
                )
            } else {
                slow(builder)
            }
        }
        Operation::PrependInt(value, tail) | Operation::PrependRef(value, tail) => {
            emit_inline_prepend_int(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                output,
                value,
                tail,
                matches!(operation, Operation::PrependRef(_, _)),
                donor,
                roots,
                live,
                registers,
                exit,
            )
        }
        Operation::HeadInt(value)
        | Operation::TailInts(value)
        | Operation::HeadRef(value)
        | Operation::TailRefs(value) => {
            let (layout, field, op) = match *operation {
                Operation::HeadInt(_) => (wings_abi::HEAP_LAYOUT_CONS_LIST, 0, HEAP_HEAD_INT),
                Operation::TailInts(_) => (wings_abi::HEAP_LAYOUT_CONS_LIST, 1, HEAP_TAIL_INTS),
                Operation::HeadRef(_) => (wings_abi::HEAP_LAYOUT_CONS_REF_LIST, 0, HEAP_HEAD_REF),
                Operation::TailRefs(_) => (wings_abi::HEAP_LAYOUT_CONS_REF_LIST, 1, HEAP_TAIL_REFS),
                _ => unreachable!(),
            };
            let result = emit_inline_slot_read(
                builder,
                pointer_type,
                context,
                value,
                registers[value],
                layout,
                field,
                checked_slots,
                |builder| {
                    call_heap(
                        builder,
                        pointer_type,
                        context,
                        budget,
                        heap_signature,
                        op,
                        registers[value],
                        output,
                        exit,
                    )
                },
            );
            // `TailInts` slow path on `INT_SLICE_LAYOUT` may allocate a tail
            // slot and grow `heap_slots`, invalidating cached raw pointers.
            if matches!(operation, Operation::TailInts(_)) {
                checked_slots.clear();
            }
            result
        }
        Operation::IsEmptyInts(value) => super::list::emit_inline_is_empty_ints(
            builder,
            pointer_type,
            context,
            registers[value],
            |builder| {
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    HEAP_IS_EMPTY_INTS,
                    registers[value],
                    output,
                    exit,
                )
            },
        ),
        Operation::EmptyInts => emit_inline_empty_ints(
            builder,
            pointer_type,
            context,
            roots,
            live,
            registers,
            |builder| {
                let argument = builder.ins().iconst(types::I64, 0);
                call_heap(
                    builder,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    HEAP_EMPTY_INTS,
                    argument,
                    output,
                    exit,
                )
            },
        ),
        Operation::Fail(Some(message)) => {
            let value = call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                wings_abi::HEAP_FAIL_MESSAGE,
                registers[message],
                output,
                exit,
            );
            let status = builder
                .ins()
                .iconst(types::I32, i64::from(wings_abi::STATUS_FAILED));
            builder.ins().jump(exit, &[status]);
            let dead = builder.create_block();
            builder.switch_to_block(dead);
            builder.seal_block(dead);
            value
        }
        Operation::Collect => {
            let argument = builder.ins().iconst(types::I64, 0);
            call_heap(
                builder,
                pointer_type,
                context,
                budget,
                heap_signature,
                HEAP_COLLECT,
                argument,
                output,
                exit,
            )
        }
        _ => unreachable!("expected heap operation"),
    }
}
