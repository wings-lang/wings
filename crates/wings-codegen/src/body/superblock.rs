use super::*;
use crate::emit::{emit_pure_scalar, is_pure_scalar, poll_control};

pub(super) struct SuperblockResult {
    pub(super) next_index: usize,
    pub(super) tail_polled: bool,
    pub(super) prepaid_until: usize,
}

pub(super) fn try_emit_superblock(
    module: &mut ObjectModule,
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    index: usize,
) -> Option<SuperblockResult> {
    let function = &emitter.prepared.function;
    let analysis = &emitter.prepared.analysis;
    let plan = &emitter.prepared.plan;
    let is_superblock_op = |idx: usize| -> bool {
        is_pure_scalar(&function.instructions[idx].operation) || analysis.is_no_op_heap(idx)
    };
    if !is_superblock_op(index) {
        return None;
    }
    let max_end = (index + 32).min(function.instructions.len());
    let mut end = index + 1;
    while end < max_end && is_superblock_op(end) {
        end += 1;
    }
    // Fold a pure-scalar loop body's `EndLoop` + next header charge into this
    // single poll so scalar-tailed loops execute one safepoint per iteration
    // instead of two. For rooted functions, only fold when the exact live-root
    // set at `index` matches the live-root set at `EndLoop` (which is true when
    // no references are defined or die across the pure-scalar tail `index..end`).
    let end_loop_roots_match = emitter.env.roots.is_none()
        || (end < function.instructions.len() && plan.at[index] == plan.at[end]);
    let fold_end_loop = end_loop_roots_match
        && end < function.instructions.len()
        && matches!(function.instructions[end].operation, Operation::EndLoop(_))
        && emitter.loops.last().is_some_and(|entry| !entry.3);
    let extra_loop_steps = if fold_end_loop {
        1 + emitter.loops.last().map_or(0, |entry| entry.2)
    } else {
        0
    };
    let is_tail = end == function.instructions.len() && (end - index) < 32;
    let block_steps = (end - index) + usize::from(is_tail) + extra_loop_steps;
    let total_steps = emitter.deferred_steps + block_steps;
    if block_steps < 2 && emitter.deferred_steps == 0 {
        return None;
    }
    debug::set_location(module, builder, function.instructions[index].source);
    // Emit a single amortized safepoint covering any prior deferred steps plus
    // the entire pure-scalar superblock, then emit the body once without
    // duplicating fast/slow machine code or a multi-argument join block.
    poll_control(
        builder,
        &emitter.env,
        &plan.at[index],
        emitter.published_roots,
        &emitter.registers,
        total_steps as i64,
    );
    if emitter.published_roots != Some(plan.at[index].as_slice()) {
        emitter.published_roots = None;
    }
    emitter.deferred_steps = 0;

    for current in index..end {
        debug::set_location(module, builder, function.instructions[current].source);
        let value = if let Some(target) = analysis.forwarded[current] {
            emitter.registers[target]
        } else if analysis.elided[current] {
            builder.ins().iconst(types::I64, 0)
        } else {
            emit_pure_scalar(
                builder,
                &function.instructions[current].operation,
                frame::scalar_params(emitter.kind, &emitter.parameters),
                &emitter.registers,
                &emitter.register_types,
                emitter.env.exit,
            )
        };
        emitter.registers.push(value);
    }
    Some(SuperblockResult {
        next_index: end,
        tail_polled: is_tail,
        prepaid_until: if fold_end_loop { end + 1 } else { 0 },
    })
}
