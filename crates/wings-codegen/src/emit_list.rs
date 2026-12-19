use super::*;
use wings_abi::{
    HEAP_LAYOUT_CONS_LIST, HEAP_LAYOUT_EMPTY_LIST, HEAP_LAYOUT_INT_SLICE, HEAP_SLOT_INLINE_OFFSET,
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
    let (_, layout) = super::emit_heap::emit_inline_slot_checked(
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

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_cursor(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context: Value,
    part: ScalarListCursor,
    list: Value,
    index: Value,
    exit: Block,
    slice_item: impl FnOnce(&mut FunctionBuilder<'_>) -> Value,
) -> Value {
    let invalid = builder.create_block();
    builder.set_cold_block(invalid);
    let (slot, layout) = super::emit_heap::emit_inline_slot_checked(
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
                HEAP_SLOT_INLINE_OFFSET + 8,
            );
            let length = builder.ins().uextend(types::I64, length);
            let more = builder.ins().icmp(IntCC::UnsignedLessThan, index, length);
            builder.ins().uextend(types::I64, more)
        }
        ScalarListCursor::Item => slice_item(builder),
        ScalarListCursor::NextList => list,
        ScalarListCursor::NextIndex => builder.ins().iadd_imm(index, 1),
    };
    builder.ins().jump(done, &[value]);
    builder.switch_to_block(done);
    builder.block_params(done)[0]
}
