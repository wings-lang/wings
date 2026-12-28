use super::*;

pub(super) type BranchState = (Block, Block, bool, bool);
pub(super) type LoopState = (Block, Block, usize, bool);

pub(super) fn scalar_header_steps(
    function: &Function,
    analysis: &crate::sra::RecordAnalysis,
    start: usize,
    has_roots: bool,
) -> usize {
    for (offset, instruction) in function.instructions[start..].iter().take(32).enumerate() {
        if matches!(instruction.operation, Operation::While(..)) {
            return if offset == 0 { 0 } else { 1 + offset };
        }
        if !crate::emit::is_pure_scalar(&instruction.operation)
            && !analysis.is_no_op_heap(start + offset)
        {
            break;
        }
        if has_roots && crate::emit::needs_inline_roots(&instruction.operation) {
            break;
        }
    }
    0
}

pub(super) fn emit_loop_entry(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    initials: &[usize],
    header_steps: usize,
) -> usize {
    let arity = initials.len();
    if emitter.block_terminated {
        let dummy = builder.create_block();
        emitter.loops.push((dummy, dummy, 0, true));
        for _ in 0..arity {
            emitter.registers.push(emitter.env.context_ptr);
        }
        return arity;
    }
    let header = builder.create_block();
    let after = builder.create_block();
    for _ in 0..arity {
        builder.append_block_param(header, types::I64);
        builder.append_block_param(after, types::I64);
    }
    let args: Vec<Value> = initials.iter().map(|&reg| emitter.registers[reg]).collect();
    builder.ins().jump(header, &args);
    builder.switch_to_block(header);
    emitter.published_roots = None;
    emitter.loops.push((header, after, header_steps, false));
    emitter
        .registers
        .extend_from_slice(builder.block_params(header));
    arity
}

pub(super) fn emit_end_if_entry(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    values: &[usize],
) -> Result<usize, String> {
    let (_, merge_block, mut merge_reachable, outer_terminated) =
        emitter.branches.pop().ok_or("missing validated branch")?;
    if outer_terminated {
        for _ in 0..values.len() {
            emitter.registers.push(emitter.env.context_ptr);
        }
        emitter.block_terminated = true;
        return Ok(values.len());
    }
    if !emitter.block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| emitter.registers[reg]).collect();
        builder.ins().jump(merge_block, &args);
        merge_reachable = true;
    }
    builder.switch_to_block(merge_block);
    emitter.block_terminated = !merge_reachable;
    emitter.published_roots = None;
    emitter
        .registers
        .extend_from_slice(builder.block_params(merge_block));
    if !merge_reachable {
        builder.ins().trap(crate::llvm::TrapCode::unwrap_user(1));
    }
    Ok(values.len())
}

pub(super) fn emit_end_loop(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    values: &[usize],
) -> Result<(), String> {
    let (header, after, _, outer_terminated) =
        emitter.loops.pop().ok_or("missing validated loop")?;
    if outer_terminated {
        for _ in 0..values.len() {
            emitter.registers.push(emitter.env.context_ptr);
        }
        emitter.block_terminated = true;
        return Ok(());
    }
    if !emitter.block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| emitter.registers[reg]).collect();
        builder.ins().jump(header, &args);
    }
    builder.switch_to_block(after);
    emitter.block_terminated = false;
    emitter.published_roots = None;
    emitter
        .registers
        .extend_from_slice(builder.block_params(after));
    Ok(())
}

pub(super) fn emit_while(
    builder: &mut FunctionBuilder<'_>,
    emitter: &BodyEmitter<'_>,
    condition: usize,
    exit_values: &[usize],
) -> Result<Value, String> {
    let (_, after, _, outer_terminated) = *emitter.loops.last().ok_or("missing validated loop")?;
    if outer_terminated || emitter.block_terminated {
        return Ok(emitter.env.context_ptr);
    }
    let body = builder.create_block();
    let exit_args: Vec<Value> = exit_values
        .iter()
        .map(|&reg| emitter.registers[reg])
        .collect();
    builder
        .ins()
        .brif(emitter.registers[condition], body, &[], after, &exit_args);
    builder.switch_to_block(body);
    Ok(builder.ins().iconst(types::I64, 0))
}

pub(super) fn emit_break(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    depth: usize,
    values: &[usize],
) -> Result<Value, String> {
    let index = emitter
        .loops
        .len()
        .checked_sub(depth + 1)
        .ok_or("missing validated loop")?;
    let (_, after, _, outer_terminated) =
        *emitter.loops.get(index).ok_or("missing validated loop")?;
    if !outer_terminated && !emitter.block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| emitter.registers[reg]).collect();
        builder.ins().jump(after, &args);
        emitter.block_terminated = true;
    }
    Ok(emitter.env.context_ptr)
}

pub(super) fn emit_continue(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    depth: usize,
    values: &[usize],
) -> Result<Value, String> {
    let index = emitter
        .loops
        .len()
        .checked_sub(depth + 1)
        .ok_or("missing validated loop")?;
    let (header, _, _, outer_terminated) =
        *emitter.loops.get(index).ok_or("missing validated loop")?;
    if !outer_terminated && !emitter.block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| emitter.registers[reg]).collect();
        builder.ins().jump(header, &args);
        emitter.block_terminated = true;
    }
    Ok(emitter.env.context_ptr)
}

pub(super) fn emit_return(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    state: usize,
    reply: usize,
) -> Value {
    let context_ptr = emitter.env.context_ptr;
    if !emitter.block_terminated {
        match emitter.kind {
            BodyKind::Handler | BodyKind::LeafHandler | BodyKind::InlineLeafHandler { .. } => {
                let output_offset = std::mem::offset_of!(ScalarContext, output) as i32;
                builder.ins().store(
                    MemFlags::new(),
                    emitter.registers[state],
                    context_ptr,
                    output_offset,
                );
                builder.ins().store(
                    MemFlags::new(),
                    emitter.registers[reply],
                    context_ptr,
                    output_offset + 8,
                );
                let status = builder.ins().iconst(types::I32, 0);
                builder.ins().jump(emitter.env.exit, &[status]);
            }
            BodyKind::Procedure { .. } => {
                crate::emit::flush_budget(builder, context_ptr, emitter.env.budget);
                frame::unlink_shadow_roots(builder, emitter.env.roots);
                if emitter.deferred_fault_frame.is_none() {
                    frame::emit_fault_pop(builder, context_ptr);
                }
                let ok = builder.ins().iconst(types::I32, 0);
                builder.ins().return_(&[ok, emitter.registers[reply]]);
            }
        }
        emitter.block_terminated = true;
    }
    context_ptr
}

pub(super) fn emit_if(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    condition: usize,
) -> Value {
    let else_block = builder.create_block();
    let merge_block = builder.create_block();
    if emitter.block_terminated {
        emitter
            .branches
            .push((else_block, merge_block, false, true));
        return emitter.env.context_ptr;
    }
    let then_block = builder.create_block();
    builder.ins().brif(
        emitter.registers[condition],
        then_block,
        &[],
        else_block,
        &[],
    );
    builder.switch_to_block(then_block);
    emitter
        .branches
        .push((else_block, merge_block, false, false));
    builder.ins().iconst(types::I64, 0)
}

pub(super) fn emit_else(
    builder: &mut FunctionBuilder<'_>,
    emitter: &mut BodyEmitter<'_>,
    values: &[usize],
) -> Result<Value, String> {
    let (else_block, merge_block, merge_reachable, outer_terminated) = emitter
        .branches
        .last_mut()
        .ok_or("missing validated branch")?;
    if *outer_terminated {
        return Ok(emitter.env.context_ptr);
    }
    let else_block = *else_block;
    let merge_block = *merge_block;
    for _ in 0..values.len() {
        builder.append_block_param(merge_block, types::I64);
    }
    if !emitter.block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| emitter.registers[reg]).collect();
        builder.ins().jump(merge_block, &args);
        *merge_reachable = true;
    }
    builder.switch_to_block(else_block);
    emitter.block_terminated = false;
    emitter.published_roots = None;
    Ok(builder.ins().iconst(types::I64, 0))
}
