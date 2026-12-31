mod checked_slot;

pub(crate) use super::heap_alloc::is_inline_alloc_op;
use super::heap_alloc::{emit_inline_empty_ints, emit_inline_record_new};
use super::heap_reuse::{emit_inline_prepend_int, pack_triple};
use super::string::emit_inline_string_op;
use super::{FrameEnv, call_heap};
use crate::sra::RecordAnalysis;
use crate::*;
pub(crate) use checked_slot::CheckedSlotCache;
use checked_slot::{BytesReadSpec, SlotReadSpec, emit_inline_bytes_read, emit_inline_slot_read};

/// Shared per-instruction context for managed heap operation emission.
pub(crate) struct HeapEmitCtx<'a> {
    pub(crate) env: FrameEnv,
    pub(crate) output: Value,
    pub(crate) function: &'a Function,
    pub(crate) index: usize,
    pub(crate) optimize: bool,
    pub(crate) analysis: &'a RecordAnalysis,
    pub(crate) donor: Option<Value>,
    pub(crate) live: &'a [usize],
    pub(crate) live_after: &'a [usize],
    pub(crate) registers: &'a [Value],
}

impl HeapEmitCtx<'_> {
    #[inline]
    fn output_arg(&self, builder: &mut FunctionBuilder<'_>) -> Value {
        if self.env.pointer_type == types::I64 {
            self.output
        } else {
            builder.ins().uextend(types::I64, self.output)
        }
    }

    fn call_triple(&self, builder: &mut FunctionBuilder<'_>) -> Value {
        let operation = pack_triple(
            builder,
            self.function,
            self.index,
            self.analysis,
            self.live_after,
            self.registers,
            self.output,
        );
        let argument = self.output_arg(builder);
        call_heap(builder, &self.env, operation, argument, self.output)
    }
}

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

pub(crate) fn emit_heap_op(
    builder: &mut FunctionBuilder<'_>,
    ctx: &HeapEmitCtx<'_>,
    operation: &Operation,
    checked_slots: &mut CheckedSlotCache,
) -> Value {
    let env = &ctx.env;
    let output = ctx.output;
    let registers = ctx.registers;
    match *operation {
        Operation::ListCursor(part, list, offset) => super::list::emit_cursor(
            builder,
            env,
            part,
            registers[list],
            registers[offset],
            |builder| {
                builder
                    .ins()
                    .store(MemFlags::new(), registers[offset], output, 0);
                call_heap(
                    builder,
                    env,
                    wings_abi::HEAP_INT_SLICE_AT,
                    registers[list],
                    output,
                )
            },
        ),
        Operation::BytesLen(_) | Operation::ByteAt(_, _) | Operation::ReadI64Be(_, _) => {
            emit_bytes_read(builder, ctx, operation, checked_slots)
        }
        Operation::StringLen(_) | Operation::StringAt(_, _) | Operation::EqualStrings(_, _) => {
            emit_inline_string_op(builder, ctx, operation)
        }
        Operation::MapEmpty(flags) => {
            let arg = builder.ins().iconst(types::I64, i64::from(flags));
            call_heap(builder, env, wings_abi::HEAP_MAP_EMPTY, arg, output)
        }
        Operation::MapLen(map) => emit_inline_slot_read(
            builder,
            env,
            SlotReadSpec {
                reg: map,
                reference: registers[map],
                expected_layout: wings_abi::HEAP_LAYOUT_MAP,
                field_index: 0,
            },
            checked_slots,
            |builder| {
                call_heap(
                    builder,
                    env,
                    wings_abi::HEAP_MAP_LEN,
                    registers[map],
                    output,
                )
            },
        ),
        Operation::Stdlib {
            function: wings_stdlib::Runtime::ByteLen,
            ref arguments,
        } => super::string::emit_inline_string_byte_len(
            builder,
            env.pointer_type,
            env.context_ptr,
            registers[arguments[0]],
            |builder| ctx.call_triple(builder),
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
        | Operation::JsonPush(_, _) => ctx.call_triple(builder),
        Operation::PackBytes { ref arguments, .. }
        | Operation::PackObject(ref arguments)
        | Operation::JsonExtend(ref arguments) => {
            let opcode =
                super::heap_reuse::pack_arguments(builder, operation, arguments, registers, output);
            let argument = ctx.output_arg(builder);
            call_heap(builder, env, opcode, argument, output)
        }
        Operation::JsonNull
        | Operation::JsonObject
        | Operation::JsonParse { .. }
        | Operation::JsonGet { .. }
        | Operation::JsonAt { .. }
        | Operation::JsonAsStr { .. }
        | Operation::JsonAsInt { .. }
        | Operation::JsonAsFloat { .. }
        | Operation::JsonAsBool { .. } => super::json::emit_json_op(builder, ctx, operation),
        Operation::RecordNew {
            schema,
            ref arguments,
        } => emit_record_new(builder, ctx, operation, schema, arguments),
        Operation::RecordField { value, field } => {
            emit_record_field(builder, ctx, value, field, checked_slots)
        }
        Operation::PrependInt(value, tail) | Operation::PrependRef(value, tail) => {
            emit_inline_prepend_int(
                builder,
                ctx,
                value,
                tail,
                matches!(operation, Operation::PrependRef(_, _)),
            )
        }
        Operation::HeadInt(_)
        | Operation::TailInts(_)
        | Operation::HeadRef(_)
        | Operation::TailRefs(_) => emit_cons_access(builder, ctx, operation, checked_slots),
        Operation::IsEmptyInts(value) => super::list::emit_inline_is_empty_ints(
            builder,
            env.pointer_type,
            env.context_ptr,
            registers[value],
            |builder| call_heap(builder, env, HEAP_IS_EMPTY_INTS, registers[value], output),
        ),
        Operation::EmptyInts => emit_inline_empty_ints(builder, ctx, |builder| {
            let argument = builder.ins().iconst(types::I64, 0);
            call_heap(builder, env, HEAP_EMPTY_INTS, argument, output)
        }),
        Operation::Fail(Some(message)) => {
            let value = call_heap(
                builder,
                env,
                wings_abi::HEAP_FAIL_MESSAGE,
                registers[message],
                output,
            );
            let status = builder
                .ins()
                .iconst(types::I32, i64::from(wings_abi::STATUS_FAILED));
            builder.ins().jump(env.exit, &[status]);
            let dead = builder.create_block();
            builder.switch_to_block(dead);
            builder.seal_block(dead);
            value
        }
        Operation::Collect => {
            let argument = builder.ins().iconst(types::I64, 0);
            call_heap(builder, env, HEAP_COLLECT, argument, output)
        }
        _ => unreachable!("expected heap operation"),
    }
}

fn emit_bytes_read(
    builder: &mut FunctionBuilder<'_>,
    ctx: &HeapEmitCtx<'_>,
    operation: &Operation,
    checked_slots: &mut CheckedSlotCache,
) -> Value {
    let (value, op_code, index_reg, width) = match *operation {
        Operation::BytesLen(value) => (value, wings_abi::HEAP_BYTES_LEN, None, 0),
        Operation::ByteAt(value, idx) => (value, wings_abi::HEAP_BYTE_AT, Some(idx), 1),
        Operation::ReadI64Be(value, idx) => (value, wings_abi::HEAP_READ_I64_BE, Some(idx), 8),
        _ => unreachable!(),
    };
    let index_val = index_reg.map(|idx| ctx.registers[idx]);
    emit_inline_bytes_read(
        builder,
        &ctx.env,
        BytesReadSpec {
            reg: value,
            reference: ctx.registers[value],
            index: index_val,
            width,
            guarded: ctx.optimize && crate::value_flow::guarded_read(ctx.function, ctx.index),
        },
        checked_slots,
        |builder| {
            let zero = builder.ins().iconst(types::I64, 0);
            builder
                .ins()
                .store(MemFlags::new(), ctx.registers[value], ctx.output, 0);
            builder
                .ins()
                .store(MemFlags::new(), index_val.unwrap_or(zero), ctx.output, 8);
            builder.ins().store(MemFlags::new(), zero, ctx.output, 16);
            let argument = ctx.output_arg(builder);
            call_heap(builder, &ctx.env, op_code, argument, ctx.output)
        },
    )
}

fn emit_record_new(
    builder: &mut FunctionBuilder<'_>,
    ctx: &HeapEmitCtx<'_>,
    operation: &Operation,
    schema: u16,
    arguments: &[usize],
) -> Value {
    let slow = |builder: &mut FunctionBuilder<'_>| {
        let identifier = builder.ins().iconst(types::I64, i64::from(schema));
        builder
            .ins()
            .store(MemFlags::new(), identifier, ctx.output, 0);
        for (index, register) in arguments.iter().enumerate() {
            builder.ins().store(
                MemFlags::new(),
                ctx.registers[*register],
                ctx.output,
                ((index + 1) * 8) as i32,
            );
        }
        let argument = ctx.output_arg(builder);
        call_heap(
            builder,
            &ctx.env,
            wings_abi::HEAP_RECORD_NEW,
            argument,
            ctx.output,
        )
    };
    if is_inline_alloc_op(ctx.function, operation) {
        emit_inline_record_new(builder, ctx, schema, arguments, slow)
    } else {
        slow(builder)
    }
}

fn emit_record_field(
    builder: &mut FunctionBuilder<'_>,
    ctx: &HeapEmitCtx<'_>,
    value: usize,
    field: usize,
    checked_slots: &mut CheckedSlotCache,
) -> Value {
    let wings_abi::ValueType::RecordRef(schema) = ctx.function.instructions[value].ty else {
        unreachable!("validated record")
    };
    let slow = |builder: &mut FunctionBuilder<'_>| {
        let identifier = builder.ins().iconst(types::I64, i64::from(schema));
        let index = builder.ins().iconst(types::I64, field as i64);
        builder
            .ins()
            .store(MemFlags::new(), identifier, ctx.output, 0);
        builder
            .ins()
            .store(MemFlags::new(), ctx.registers[value], ctx.output, 8);
        builder.ins().store(MemFlags::new(), index, ctx.output, 16);
        let argument = ctx.output_arg(builder);
        call_heap(
            builder,
            &ctx.env,
            wings_abi::HEAP_RECORD_FIELD,
            argument,
            ctx.output,
        )
    };
    if field < wings_abi::HEAP_SLOT_INLINE_FIELDS {
        emit_inline_slot_read(
            builder,
            &ctx.env,
            SlotReadSpec {
                reg: value,
                reference: ctx.registers[value],
                expected_layout: wings_abi::HEAP_LAYOUT_NAMED_BASE + schema,
                field_index: field,
            },
            checked_slots,
            slow,
        )
    } else {
        slow(builder)
    }
}

fn emit_cons_access(
    builder: &mut FunctionBuilder<'_>,
    ctx: &HeapEmitCtx<'_>,
    operation: &Operation,
    checked_slots: &mut CheckedSlotCache,
) -> Value {
    let (value, layout, field, op) = match *operation {
        Operation::HeadInt(v) => (v, wings_abi::HEAP_LAYOUT_CONS_LIST, 0, HEAP_HEAD_INT),
        Operation::TailInts(v) => (v, wings_abi::HEAP_LAYOUT_CONS_LIST, 1, HEAP_TAIL_INTS),
        Operation::HeadRef(v) => (v, wings_abi::HEAP_LAYOUT_CONS_REF_LIST, 0, HEAP_HEAD_REF),
        Operation::TailRefs(v) => (v, wings_abi::HEAP_LAYOUT_CONS_REF_LIST, 1, HEAP_TAIL_REFS),
        _ => unreachable!(),
    };
    let result = emit_inline_slot_read(
        builder,
        &ctx.env,
        SlotReadSpec {
            reg: value,
            reference: ctx.registers[value],
            expected_layout: layout,
            field_index: field,
        },
        checked_slots,
        |builder| call_heap(builder, &ctx.env, op, ctx.registers[value], ctx.output),
    );
    // `TailInts` slow path on `INT_SLICE_LAYOUT` may allocate a tail
    // slot and grow `heap_slots`, invalidating cached raw pointers.
    if matches!(operation, Operation::TailInts(_)) {
        checked_slots.clear();
    }
    result
}
