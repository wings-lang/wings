use super::heap::emit_inline_slot_checked;
use super::{BudgetVars, ShadowRoots, call_heap, publish_roots};
use crate::*;

#[allow(clippy::too_many_arguments)]
fn call_string_slow(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    op_code: u32,
    a0: Value,
    a1: Option<Value>,
    exit: Block,
) -> Value {
    let zero = builder.ins().iconst(types::I64, 0);
    builder.ins().store(MemFlags::new(), a0, output, 0);
    builder
        .ins()
        .store(MemFlags::new(), a1.unwrap_or(zero), output, 8);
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
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_string_op(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    budget: BudgetVars,
    heap_signature: SigRef,
    output: Value,
    operation: &Operation,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
    exit: Block,
) -> Value {
    match *operation {
        Operation::StringLen(value) => {
            emit_inline_string_len(builder, pointer_type, context, registers[value], |b| {
                call_string_slow(
                    b,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    output,
                    wings_abi::HEAP_STRING_LEN,
                    registers[value],
                    None,
                    exit,
                )
            })
        }
        Operation::StringAt(value, index) => emit_inline_string_at(
            builder,
            pointer_type,
            context,
            registers[value],
            registers[index],
            roots,
            live,
            registers,
            |b| {
                call_string_slow(
                    b,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    output,
                    wings_abi::HEAP_STRING_AT,
                    registers[value],
                    Some(registers[index]),
                    exit,
                )
            },
        ),
        Operation::EqualStrings(left, right) => emit_inline_equal_strings(
            builder,
            pointer_type,
            context,
            registers[left],
            registers[right],
            roots,
            live,
            registers,
            |b| {
                call_string_slow(
                    b,
                    pointer_type,
                    context,
                    budget,
                    heap_signature,
                    output,
                    wings_abi::HEAP_EQUAL_STRINGS,
                    registers[left],
                    Some(registers[right]),
                    exit,
                )
            },
        ),
        _ => unreachable!(),
    }
}

/// Emits a zero-call O(1) inline fast path for `StringLen` reading the 32-bit
/// `char_len` packed into `Slot::inline_fields[1]` (`HEAP_SLOT_STRING_CHAR_LEN_OFFSET`).
pub(super) fn emit_inline_string_len(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    emit_inline_string_meta(
        builder,
        pointer_type,
        context,
        reference,
        wings_abi::HEAP_SLOT_STRING_CHAR_LEN_OFFSET,
        slow_fallback,
    )
}

/// Emits a zero-call O(1) inline fast path for dynamic `Stdlib::ByteLen`
/// reading the 32-bit `byte_len` packed into `Slot::inline_fields[1]`
/// (`HEAP_SLOT_STRING_BYTE_LEN_OFFSET`).
pub(super) fn emit_inline_string_byte_len(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    emit_inline_string_meta(
        builder,
        pointer_type,
        context,
        reference,
        wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET,
        slow_fallback,
    )
}

fn emit_inline_string_meta(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    meta_offset: i32,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    let (slot_ptr, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        reference,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let len = builder
        .ins()
        .uload32(MemFlags::new(), slot_ptr, meta_offset);
    builder.ins().jump(done_block, &[len]);

    builder.switch_to_block(slow_block);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

/// Emits a zero-call O(1) inline fast path for `StringAt` on ASCII strings
/// (`byte_len == char_len` and `index <u char_len`), falling back to `slow_fallback`
/// (with lazy root publication) for multi-byte UTF-8 or out-of-bounds indices.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_string_at(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    index: Value,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    let (slot_ptr, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        reference,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let byte_len = builder.ins().uload32(
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET,
    );
    let char_len = builder.ins().uload32(
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_STRING_CHAR_LEN_OFFSET,
    );
    let is_ascii = builder.ins().icmp(IntCC::Equal, byte_len, char_len);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, index, char_len);
    let fast_ok = builder.ins().band(is_ascii, in_bounds);
    let fast_load = builder.create_block();
    builder.ins().brif(fast_ok, fast_load, &[], slow_block, &[]);

    builder.switch_to_block(fast_load);
    let data_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        slot_ptr,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    let offset = if pointer_type == types::I64 {
        index
    } else {
        builder.ins().ireduce(pointer_type, index)
    };
    let elem_ptr = builder.ins().iadd(data_ptr, offset);
    let code_point = builder
        .ins()
        .uload8(types::I64, MemFlags::new(), elem_ptr, 0);
    builder.ins().jump(done_block, &[code_point]);

    builder.switch_to_block(slow_block);
    publish_roots(builder, pointer_type, roots, live, registers);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

/// Emits an inline fast path for `EqualStrings` that resolves length/char-count
/// mismatches, handle/pointer identity, empty strings, all short strings
/// (`1..=16` bytes via strictly-in-bounds overlapping unaligned loads), and
/// first-8-byte mismatches on longer strings without a runtime call or eager
/// root publication.
#[allow(clippy::too_many_arguments)]
pub(super) fn emit_inline_equal_strings(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    left: Value,
    right: Value,
    roots: Option<ShadowRoots>,
    live: &[usize],
    registers: &[Value],
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    let (left_slot, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        left,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let (right_slot, _) = emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        right,
        slow_block,
        |builder, slot_layout| {
            builder.ins().icmp_imm(
                IntCC::Equal,
                slot_layout,
                i64::from(wings_abi::HEAP_LAYOUT_STRING),
            )
        },
    );
    let meta_left = builder.ins().load(
        types::I64,
        MemFlags::new(),
        left_slot,
        wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET,
    );
    let meta_right = builder.ins().load(
        types::I64,
        MemFlags::new(),
        right_slot,
        wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET,
    );
    let same_meta = builder.ins().icmp(IntCC::Equal, meta_left, meta_right);
    let meta_eq_block = builder.create_block();
    let false_meta = builder.ins().iconst(types::I64, 0);
    builder
        .ins()
        .brif(same_meta, meta_eq_block, &[], done_block, &[false_meta]);

    builder.switch_to_block(meta_eq_block);
    let ptr_left = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        left_slot,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    let ptr_right = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        right_slot,
        wings_abi::HEAP_SLOT_INLINE_OFFSET,
    );
    let same_handle = builder.ins().icmp(IntCC::Equal, left, right);
    let is_empty = builder.ins().icmp_imm(IntCC::Equal, meta_left, 0);
    let same_ptr = builder.ins().icmp(IntCC::Equal, ptr_left, ptr_right);
    let t0 = builder.ins().bor(same_handle, is_empty);
    let trivial_eq = builder.ins().bor(t0, same_ptr);
    let true_trivial = builder.ins().iconst(types::I64, 1);
    let compare_bytes = builder.create_block();
    builder
        .ins()
        .brif(trivial_eq, done_block, &[true_trivial], compare_bytes, &[]);

    builder.switch_to_block(compare_bytes);
    // `meta_left` packs `(char_len << 32) | byte_len`, and `is_empty` was
    // excluded above, so `byte_len >= 1`.
    let byte_len_32 = builder.ins().ireduce(types::I32, meta_left);
    let byte_len = if pointer_type == types::I64 {
        builder.ins().uextend(types::I64, byte_len_32)
    } else {
        byte_len_32
    };
    let is_ge_8 = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, byte_len, 8);
    let ge_8_block = builder.create_block();
    let lt_8_block = builder.create_block();
    builder
        .ins()
        .brif(is_ge_8, ge_8_block, &[], lt_8_block, &[]);

    // `byte_len >= 8`: load first 8 bytes once; resolve `8..=16` via one
    // overlapping tail load, or reject `> 16` prefix mismatches inline before
    // falling back to the budgeted runtime comparison. All payload loads use
    // `load_unaligned` (`align 1`) because string views can start at any byte.
    builder.switch_to_block(ge_8_block);
    let l0_64 = builder.ins().load_unaligned(types::I64, ptr_left, 0);
    let r0_64 = builder.ins().load_unaligned(types::I64, ptr_right, 0);
    let is_le_16 = builder
        .ins()
        .icmp_imm(IntCC::UnsignedLessThanOrEqual, byte_len, 16);
    let len_8_to_16_block = builder.create_block();
    let gt_16_block = builder.create_block();
    builder
        .ins()
        .brif(is_le_16, len_8_to_16_block, &[], gt_16_block, &[]);

    builder.switch_to_block(len_8_to_16_block);
    let tail_off_8 = builder.ins().iadd_imm(byte_len, -8);
    let l1_ptr_8 = builder.ins().iadd(ptr_left, tail_off_8);
    let r1_ptr_8 = builder.ins().iadd(ptr_right, tail_off_8);
    let l1_64 = builder.ins().load_unaligned(types::I64, l1_ptr_8, 0);
    let r1_64 = builder.ins().load_unaligned(types::I64, r1_ptr_8, 0);
    let d0_64 = builder.ins().bxor(l0_64, r0_64);
    let d1_64 = builder.ins().bxor(l1_64, r1_64);
    let diff_64 = builder.ins().bor(d0_64, d1_64);
    let eq_64 = builder.ins().icmp_imm(IntCC::Equal, diff_64, 0);
    let eq_64_i64 = builder.ins().uextend(types::I64, eq_64);
    builder.ins().jump(done_block, &[eq_64_i64]);

    builder.switch_to_block(gt_16_block);
    let same_prefix_8 = builder.ins().icmp(IntCC::Equal, l0_64, r0_64);
    let false_prefix = builder.ins().iconst(types::I64, 0);
    builder
        .ins()
        .brif(same_prefix_8, slow_block, &[], done_block, &[false_prefix]);

    // `byte_len` in `1..=7`.
    builder.switch_to_block(lt_8_block);
    let is_ge_4 = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, byte_len, 4);
    let len_4_to_7_block = builder.create_block();
    let lt_4_block = builder.create_block();
    builder
        .ins()
        .brif(is_ge_4, len_4_to_7_block, &[], lt_4_block, &[]);

    builder.switch_to_block(len_4_to_7_block);
    let l0_32 = builder.ins().load_unaligned(types::I32, ptr_left, 0);
    let r0_32 = builder.ins().load_unaligned(types::I32, ptr_right, 0);
    let tail_off_4 = builder.ins().iadd_imm(byte_len, -4);
    let l1_ptr_4 = builder.ins().iadd(ptr_left, tail_off_4);
    let r1_ptr_4 = builder.ins().iadd(ptr_right, tail_off_4);
    let l1_32 = builder.ins().load_unaligned(types::I32, l1_ptr_4, 0);
    let r1_32 = builder.ins().load_unaligned(types::I32, r1_ptr_4, 0);
    let d0_32 = builder.ins().bxor(l0_32, r0_32);
    let d1_32 = builder.ins().bxor(l1_32, r1_32);
    let diff_32 = builder.ins().bor(d0_32, d1_32);
    let eq_32 = builder.ins().icmp_imm(IntCC::Equal, diff_32, 0);
    let eq_32_i64 = builder.ins().uextend(types::I64, eq_32);
    builder.ins().jump(done_block, &[eq_32_i64]);

    // `byte_len` in `1..=3`.
    builder.switch_to_block(lt_4_block);
    let is_ge_2 = builder
        .ins()
        .icmp_imm(IntCC::UnsignedGreaterThanOrEqual, byte_len, 2);
    let len_2_to_3_block = builder.create_block();
    let len_1_block = builder.create_block();
    builder
        .ins()
        .brif(is_ge_2, len_2_to_3_block, &[], len_1_block, &[]);

    builder.switch_to_block(len_2_to_3_block);
    let l0_16 = builder.ins().load_unaligned(types::I16, ptr_left, 0);
    let r0_16 = builder.ins().load_unaligned(types::I16, ptr_right, 0);
    let tail_off_2 = builder.ins().iadd_imm(byte_len, -2);
    let l1_ptr_2 = builder.ins().iadd(ptr_left, tail_off_2);
    let r1_ptr_2 = builder.ins().iadd(ptr_right, tail_off_2);
    let l1_16 = builder.ins().load_unaligned(types::I16, l1_ptr_2, 0);
    let r1_16 = builder.ins().load_unaligned(types::I16, r1_ptr_2, 0);
    let d0_16 = builder.ins().bxor(l0_16, r0_16);
    let d1_16 = builder.ins().bxor(l1_16, r1_16);
    let diff_16 = builder.ins().bor(d0_16, d1_16);
    let eq_16 = builder.ins().icmp_imm(IntCC::Equal, diff_16, 0);
    let eq_16_i64 = builder.ins().uextend(types::I64, eq_16);
    builder.ins().jump(done_block, &[eq_16_i64]);

    // `byte_len == 1`.
    builder.switch_to_block(len_1_block);
    let b0_left = builder
        .ins()
        .uload8(types::I32, MemFlags::new(), ptr_left, 0);
    let b0_right = builder
        .ins()
        .uload8(types::I32, MemFlags::new(), ptr_right, 0);
    let eq_8 = builder.ins().icmp(IntCC::Equal, b0_left, b0_right);
    let eq_8_i64 = builder.ins().uextend(types::I64, eq_8);
    builder.ins().jump(done_block, &[eq_8_i64]);

    builder.switch_to_block(slow_block);
    publish_roots(builder, pointer_type, roots, live, registers);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}
