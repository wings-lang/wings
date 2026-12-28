use super::FrameEnv;
use crate::*;
use wings_abi::{
    HEAP_LAYOUT_CONS_LIST, HEAP_LAYOUT_EMPTY_LIST, HEAP_LAYOUT_INT_SLICE, HEAP_SLOT_EXTRA_BUFFER,
    HEAP_SLOT_EXTRA_KIND_OFFSET, HEAP_SLOT_EXTRA_NONE, HEAP_SLOT_INLINE_OFFSET,
    HEAP_SLOT_INT_SLICE_LEN_OFFSET, HEAP_SLOT_INT_SLICE_START_OFFSET,
};
use wings_ir::ScalarListCursor;

pub(super) fn emit_inline_is_empty_ints(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    reference: Value,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);
    let (_, layout) = super::heap::emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        reference,
        slow_block,
        |builder, layout| {
            let linked = builder.ins().icmp_imm(
                IntCC::UnsignedLessThanOrEqual,
                layout,
                i64::from(wings_abi::HEAP_LAYOUT_CONS_REF_LIST),
            );
            let slice =
                builder
                    .ins()
                    .icmp_imm(IntCC::Equal, layout, i64::from(HEAP_LAYOUT_INT_SLICE));
            builder.ins().bor(linked, slice)
        },
    );
    let is_empty = builder
        .ins()
        .icmp_imm(IntCC::Equal, layout, i64::from(HEAP_LAYOUT_EMPTY_LIST));
    let value = builder.ins().uextend(types::I64, is_empty);
    builder.ins().jump(done_block, &[value]);
    builder.switch_to_block(slow_block);
    let slow_value = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_value]);
    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}

pub(super) fn emit_cursor(
    builder: &mut FunctionBuilder<'_>,
    env: &FrameEnv,
    part: ScalarListCursor,
    list: Value,
    index: Value,
    slice_item: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let pointer_type = env.pointer_type;
    let context = env.context_ptr;
    let exit = env.exit;
    let invalid = builder.create_block();
    builder.set_cold_block(invalid);
    let (slot, layout) = super::heap::emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        list,
        invalid,
        |builder, layout| {
            let linked = if part == ScalarListCursor::HasNext {
                builder.ins().icmp_imm(
                    IntCC::UnsignedLessThanOrEqual,
                    layout,
                    i64::from(HEAP_LAYOUT_CONS_LIST),
                )
            } else {
                builder
                    .ins()
                    .icmp_imm(IntCC::Equal, layout, i64::from(HEAP_LAYOUT_CONS_LIST))
            };
            let slice =
                builder
                    .ins()
                    .icmp_imm(IntCC::Equal, layout, i64::from(HEAP_LAYOUT_INT_SLICE));
            builder.ins().bor(linked, slice)
        },
    );
    let slice = builder
        .ins()
        .icmp_imm(IntCC::Equal, layout, i64::from(HEAP_LAYOUT_INT_SLICE));
    let shared = builder.create_block();
    let linked = builder.create_block();
    let done = builder.create_block();
    builder.append_block_param(done, types::I64);
    builder.ins().brif(slice, shared, &[], linked, &[]);

    builder.switch_to_block(invalid);
    let status = builder
        .ins()
        .iconst(types::I32, i64::from(wings_abi::STATUS_INVALID_ROOT));
    builder.ins().jump(exit, &[status]);

    builder.switch_to_block(linked);
    let value = match part {
        ScalarListCursor::HasNext => {
            let nonempty =
                builder
                    .ins()
                    .icmp_imm(IntCC::NotEqual, layout, i64::from(HEAP_LAYOUT_EMPTY_LIST));
            builder.ins().uextend(types::I64, nonempty)
        }
        ScalarListCursor::Item => {
            builder
                .ins()
                .load(types::I64, MemFlags::new(), slot, HEAP_SLOT_INLINE_OFFSET)
        }
        ScalarListCursor::NextList => builder.ins().load(
            types::I64,
            MemFlags::new(),
            slot,
            HEAP_SLOT_INLINE_OFFSET + 8,
        ),
        ScalarListCursor::NextIndex => builder.ins().iconst(types::I64, 0),
    };
    builder.ins().jump(done, &[value]);

    builder.switch_to_block(shared);
    let value = match part {
        ScalarListCursor::HasNext => {
            let length = builder.ins().load(
                types::I32,
                MemFlags::new(),
                slot,
                HEAP_SLOT_INT_SLICE_LEN_OFFSET,
            );
            let length = builder.ins().uextend(types::I64, length);
            let more = builder.ins().icmp(IntCC::UnsignedLessThan, index, length);
            builder.ins().uextend(types::I64, more)
        }
        ScalarListCursor::Item => {
            emit_inline_int_slice_item(builder, pointer_type, context, slot, index, slice_item)
        }
        ScalarListCursor::NextList => list,
        ScalarListCursor::NextIndex => builder.ins().iadd_imm(index, 1),
    };
    builder.ins().jump(done, &[value]);
    builder.switch_to_block(done);
    builder.block_params(done)[0]
}

fn emit_inline_int_slice_item(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    slot: Value,
    index: Value,
    slow_fallback: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let slow_block = builder.create_block();
    builder.set_cold_block(slow_block);
    let load_block = builder.create_block();
    builder.append_block_param(load_block, pointer_type);
    let done_block = builder.create_block();
    builder.append_block_param(done_block, types::I64);

    let length = builder
        .ins()
        .uload32(MemFlags::new(), slot, HEAP_SLOT_INT_SLICE_LEN_OFFSET);
    let in_bounds = builder.ins().icmp(IntCC::UnsignedLessThan, index, length);
    let kind_block = builder.create_block();
    builder
        .ins()
        .brif(in_bounds, kind_block, &[], slow_block, &[]);

    builder.switch_to_block(kind_block);
    let start = builder
        .ins()
        .uload32(MemFlags::new(), slot, HEAP_SLOT_INT_SLICE_START_OFFSET);
    let elem_idx = builder.ins().iadd(start, index);
    let extra_kind = builder
        .ins()
        .uload32(MemFlags::new(), slot, HEAP_SLOT_EXTRA_KIND_OFFSET);
    let is_root =
        builder
            .ins()
            .icmp_imm(IntCC::Equal, extra_kind, i64::from(HEAP_SLOT_EXTRA_BUFFER));
    let root_block = builder.create_block();
    let tail_check = builder.create_block();
    builder
        .ins()
        .brif(is_root, root_block, &[], tail_check, &[]);

    builder.switch_to_block(root_block);
    let root_ptr = builder
        .ins()
        .load(pointer_type, MemFlags::new(), slot, HEAP_SLOT_INLINE_OFFSET);
    let root_nonnull = builder.ins().icmp_imm(IntCC::NotEqual, root_ptr, 0);
    builder
        .ins()
        .brif(root_nonnull, load_block, &[root_ptr], slow_block, &[]);

    builder.switch_to_block(tail_check);
    let is_tail = builder
        .ins()
        .icmp_imm(IntCC::Equal, extra_kind, i64::from(HEAP_SLOT_EXTRA_NONE));
    let tail_block = builder.create_block();
    builder
        .ins()
        .brif(is_tail, tail_block, &[], slow_block, &[]);

    builder.switch_to_block(tail_block);
    let owner_ref = builder
        .ins()
        .load(types::I64, MemFlags::new(), slot, HEAP_SLOT_INLINE_OFFSET);
    let (owner_slot, _) = super::heap::emit_inline_slot_checked(
        builder,
        pointer_type,
        context,
        owner_ref,
        slow_block,
        |builder, owner_layout| {
            builder
                .ins()
                .icmp_imm(IntCC::Equal, owner_layout, i64::from(HEAP_LAYOUT_INT_SLICE))
        },
    );
    let owner_kind =
        builder
            .ins()
            .uload32(MemFlags::new(), owner_slot, HEAP_SLOT_EXTRA_KIND_OFFSET);
    let owner_is_root =
        builder
            .ins()
            .icmp_imm(IntCC::Equal, owner_kind, i64::from(HEAP_SLOT_EXTRA_BUFFER));
    let owner_len =
        builder
            .ins()
            .uload32(MemFlags::new(), owner_slot, HEAP_SLOT_INT_SLICE_LEN_OFFSET);
    let owner_start = builder.ins().uload32(
        MemFlags::new(),
        owner_slot,
        HEAP_SLOT_INT_SLICE_START_OFFSET,
    );
    let owner_end = builder.ins().iadd(owner_start, owner_len);
    let within_owner = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, elem_idx, owner_end);
    let owner_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        owner_slot,
        HEAP_SLOT_INLINE_OFFSET,
    );
    let owner_nonnull = builder.ins().icmp_imm(IntCC::NotEqual, owner_ptr, 0);
    let owner_valid0 = builder.ins().band(owner_is_root, within_owner);
    let owner_valid = builder.ins().band(owner_valid0, owner_nonnull);
    builder
        .ins()
        .brif(owner_valid, load_block, &[owner_ptr], slow_block, &[]);

    builder.switch_to_block(load_block);
    let data_ptr = builder.block_params(load_block)[0];
    let byte_off = builder.ins().ishl_imm(elem_idx, 3);
    let offset = if pointer_type == types::I64 {
        byte_off
    } else {
        builder.ins().ireduce(pointer_type, byte_off)
    };
    let elem_ptr = builder.ins().iadd(data_ptr, offset);
    let item = builder.ins().load_unaligned(types::I64, elem_ptr, 0);
    builder.ins().jump(done_block, &[item]);

    builder.switch_to_block(slow_block);
    let slow_val = slow_fallback(builder);
    builder.ins().jump(done_block, &[slow_val]);

    builder.switch_to_block(done_block);
    builder.block_params(done_block)[0]
}
