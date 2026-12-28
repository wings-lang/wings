use super::*;
use crate::emit::{BudgetVars, ShadowRoots};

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

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_loop_entry(
    builder: &mut FunctionBuilder<'_>,
    loops: &mut Vec<LoopState>,
    initials: &[usize],
    header_steps: usize,
    registers: &mut Vec<Value>,
    context_ptr: Value,
    block_terminated: bool,
    published_roots: &mut Option<&[usize]>,
) -> usize {
    let arity = initials.len();
    if block_terminated {
        let dummy = builder.create_block();
        loops.push((dummy, dummy, 0, true));
        for _ in 0..arity {
            registers.push(context_ptr);
        }
        return arity;
    }
    let header = builder.create_block();
    let after = builder.create_block();
    for _ in 0..arity {
        builder.append_block_param(header, types::I64);
        builder.append_block_param(after, types::I64);
    }
    let args: Vec<Value> = initials.iter().map(|&reg| registers[reg]).collect();
    builder.ins().jump(header, &args);
    builder.switch_to_block(header);
    *published_roots = None;
    loops.push((header, after, header_steps, false));
    registers.extend_from_slice(builder.block_params(header));
    arity
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_end_if_entry(
    builder: &mut FunctionBuilder<'_>,
    branches: &mut Vec<BranchState>,
    values: &[usize],
    registers: &mut Vec<Value>,
    context_ptr: Value,
    block_terminated: &mut bool,
    published_roots: &mut Option<&[usize]>,
) -> Result<usize, String> {
    let (_, merge_block, mut merge_reachable, outer_terminated) =
        branches.pop().ok_or("missing validated branch")?;
    if outer_terminated {
        for _ in 0..values.len() {
            registers.push(context_ptr);
        }
        *block_terminated = true;
        return Ok(values.len());
    }
    if !*block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
        builder.ins().jump(merge_block, &args);
        merge_reachable = true;
    }
    builder.switch_to_block(merge_block);
    *block_terminated = !merge_reachable;
    *published_roots = None;
    registers.extend_from_slice(builder.block_params(merge_block));
    if !merge_reachable {
        builder.ins().trap(crate::llvm::TrapCode::unwrap_user(1));
    }
    Ok(values.len())
}

pub(super) fn emit_end_loop(
    builder: &mut FunctionBuilder<'_>,
    loops: &mut Vec<LoopState>,
    values: &[usize],
    registers: &mut Vec<Value>,
    context_ptr: Value,
    block_terminated: &mut bool,
    published_roots: &mut Option<&[usize]>,
) -> Result<(), String> {
    let (header, after, _, outer_terminated) = loops.pop().ok_or("missing validated loop")?;
    if outer_terminated {
        for _ in 0..values.len() {
            registers.push(context_ptr);
        }
        *block_terminated = true;
        return Ok(());
    }
    if !*block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
        builder.ins().jump(header, &args);
    }
    builder.switch_to_block(after);
    *block_terminated = false;
    *published_roots = None;
    registers.extend_from_slice(builder.block_params(after));
    Ok(())
}

pub(super) fn emit_while(
    builder: &mut FunctionBuilder<'_>,
    loops: &[LoopState],
    condition: usize,
    exit_values: &[usize],
    registers: &[Value],
    context_ptr: Value,
    block_terminated: bool,
) -> Result<Value, String> {
    let (_, after, _, outer_terminated) = *loops.last().ok_or("missing validated loop")?;
    if outer_terminated || block_terminated {
        return Ok(context_ptr);
    }
    let body = builder.create_block();
    let exit_args: Vec<Value> = exit_values.iter().map(|&reg| registers[reg]).collect();
    builder
        .ins()
        .brif(registers[condition], body, &[], after, &exit_args);
    builder.switch_to_block(body);
    Ok(builder.ins().iconst(types::I64, 0))
}

pub(super) fn emit_break(
    builder: &mut FunctionBuilder<'_>,
    loops: &[LoopState],
    depth: usize,
    values: &[usize],
    registers: &[Value],
    context_ptr: Value,
    block_terminated: &mut bool,
) -> Result<Value, String> {
    let index = loops
        .len()
        .checked_sub(depth + 1)
        .ok_or("missing validated loop")?;
    let (_, after, _, outer_terminated) = *loops.get(index).ok_or("missing validated loop")?;
    if !outer_terminated && !*block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
        builder.ins().jump(after, &args);
        *block_terminated = true;
    }
    Ok(context_ptr)
}

pub(super) fn emit_continue(
    builder: &mut FunctionBuilder<'_>,
    loops: &[LoopState],
    depth: usize,
    values: &[usize],
    registers: &[Value],
    context_ptr: Value,
    block_terminated: &mut bool,
) -> Result<Value, String> {
    let index = loops
        .len()
        .checked_sub(depth + 1)
        .ok_or("missing validated loop")?;
    let (header, _, _, outer_terminated) = *loops.get(index).ok_or("missing validated loop")?;
    if !outer_terminated && !*block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
        builder.ins().jump(header, &args);
        *block_terminated = true;
    }
    Ok(context_ptr)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn emit_return(
    builder: &mut FunctionBuilder<'_>,
    kind: BodyKind,
    state: usize,
    reply: usize,
    registers: &[Value],
    context_ptr: Value,
    budget: BudgetVars,
    roots: Option<ShadowRoots>,
    exit: Block,
    block_terminated: &mut bool,
    deferred_fault: bool,
) -> Value {
    if !*block_terminated {
        match kind {
            BodyKind::Handler | BodyKind::LeafHandler | BodyKind::InlineLeafHandler { .. } => {
                let output_offset = std::mem::offset_of!(ScalarContext, output) as i32;
                builder.ins().store(
                    MemFlags::new(),
                    registers[state],
                    context_ptr,
                    output_offset,
                );
                builder.ins().store(
                    MemFlags::new(),
                    registers[reply],
                    context_ptr,
                    output_offset + 8,
                );
                let status = builder.ins().iconst(types::I32, 0);
                builder.ins().jump(exit, &[status]);
            }
            BodyKind::Procedure { .. } => {
                crate::emit::flush_budget(builder, context_ptr, budget);
                frame::unlink_shadow_roots(builder, roots);
                if !deferred_fault {
                    frame::emit_fault_pop(builder, context_ptr);
                }
                let ok = builder.ins().iconst(types::I32, 0);
                builder.ins().return_(&[ok, registers[reply]]);
            }
        }
        *block_terminated = true;
    }
    context_ptr
}

pub(super) fn emit_if(
    builder: &mut FunctionBuilder<'_>,
    branches: &mut Vec<BranchState>,
    condition: usize,
    registers: &[Value],
    context_ptr: Value,
    block_terminated: bool,
) -> Value {
    let else_block = builder.create_block();
    let merge_block = builder.create_block();
    if block_terminated {
        branches.push((else_block, merge_block, false, true));
        return context_ptr;
    }
    let then_block = builder.create_block();
    builder
        .ins()
        .brif(registers[condition], then_block, &[], else_block, &[]);
    builder.switch_to_block(then_block);
    branches.push((else_block, merge_block, false, false));
    builder.ins().iconst(types::I64, 0)
}

pub(super) fn emit_else(
    builder: &mut FunctionBuilder<'_>,
    branches: &mut [BranchState],
    values: &[usize],
    registers: &[Value],
    context_ptr: Value,
    block_terminated: &mut bool,
    published_roots: &mut Option<&[usize]>,
) -> Result<Value, String> {
    let (else_block, merge_block, merge_reachable, outer_terminated) =
        branches.last_mut().ok_or("missing validated branch")?;
    if *outer_terminated {
        return Ok(context_ptr);
    }
    let else_block = *else_block;
    let merge_block = *merge_block;
    for _ in 0..values.len() {
        builder.append_block_param(merge_block, types::I64);
    }
    if !*block_terminated {
        let args: Vec<Value> = values.iter().map(|&reg| registers[reg]).collect();
        builder.ins().jump(merge_block, &args);
        *merge_reachable = true;
    }
    builder.switch_to_block(else_block);
    *block_terminated = false;
    *published_roots = None;
    Ok(builder.ins().iconst(types::I64, 0))
}
