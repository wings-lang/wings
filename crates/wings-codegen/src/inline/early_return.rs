use wings_ir::{Function, Instruction, Operation, Register};

/// Normalizes simple guard-return patterns inside a leaf procedure so that
/// early returns become standard `If`/`Else`/`EndIf` expressions before
/// inlining.
///
/// Specifically handles top-level guard clauses of the form:
/// ```text
///   if cond {
///       ...
///       return (state, val_a)
///   } else {
///       unit_placeholder
///   } -> ()
///   ...rest...
/// ```
/// (and the symmetric else-arm early return) where every `Operation::Return`
/// sits inside an arm of a top-level `If`/`Else`/`EndIf` whose merge result is
/// unused and whose non-returning arm is pure fall-through (or recursively
/// contains another such guard).
///
/// Only rewrites when ALL `Operation::Return` instructions are eliminated and
/// no loops or other unsupported control-flow remain; otherwise returns `None`.
pub(super) fn rewrite_simple_early_returns(function: &Function) -> Option<Function> {
    if !function
        .instructions
        .iter()
        .any(|inst| matches!(inst.operation, Operation::Return { .. }))
        || !function
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::If(_)))
        || matches!(
            function.instructions.last().map(|i| &i.operation),
            Some(Operation::Return { .. })
        )
    {
        return None;
    }
    if function.instructions.iter().any(|inst| {
        matches!(
            inst.operation,
            Operation::Loop(_)
                | Operation::While(..)
                | Operation::EndLoop(_)
                | Operation::Break { .. }
                | Operation::Continue { .. }
                | Operation::Call { .. }
                | Operation::State
        )
    }) {
        return None;
    }

    let len = function.instructions.len();
    // Precompute matching If -> (Else, EndIf) pairs.
    let mut stack = Vec::new();
    let mut if_match = vec![None; len];
    for (idx, inst) in function.instructions.iter().enumerate() {
        match inst.operation {
            Operation::If(_) => stack.push((idx, None)),
            Operation::Else(_) => {
                let top = stack.last_mut()?;
                if top.1.is_some() {
                    return None;
                }
                top.1 = Some(idx);
            }
            Operation::EndIf(_) => {
                let (if_idx, else_idx) = stack.pop()?;
                let else_idx = else_idx?;
                if_match[if_idx] = Some((else_idx, idx));
            }
            _ => {}
        }
    }
    if !stack.is_empty() {
        return None;
    }

    // Track which instructions are referenced anywhere as operands or as the
    // final reply/state, so we can confirm an early-return `EndIf` merge result
    // is dead.
    let mut used = vec![false; len];
    used[function.reply] = true;
    used[function.state] = true;
    for inst in &function.instructions {
        for op in wings_ir::operands(&inst.operation) {
            used[op] = true;
        }
    }

    let reply_ty = function.instructions[function.reply].ty;
    let mut out = Vec::with_capacity(len + 4);
    let mut map = vec![0usize; len];
    let final_reply = rewrite_range(
        function,
        0,
        len,
        function.reply,
        reply_ty,
        &if_match,
        &used,
        &mut map,
        &mut out,
    )?;

    if out
        .iter()
        .any(|inst| matches!(inst.operation, Operation::Return { .. }))
    {
        return None;
    }

    Some(Function {
        instructions: out,
        state: final_reply,
        reply: final_reply,
    })
}

/// Emits `[start..end)` into `out`, returning the output register holding the
/// final reply value (`tail_reply` if control falls through to `end`).
#[allow(clippy::too_many_arguments)]
fn rewrite_range(
    function: &Function,
    start: usize,
    end: usize,
    tail_reply: Register,
    reply_ty: wings_abi::ValueType,
    if_match: &[Option<(usize, usize)>],
    used: &[bool],
    map: &mut [usize],
    out: &mut Vec<Instruction>,
) -> Option<Register> {
    let mut idx = start;
    while idx < end {
        let inst = &function.instructions[idx];
        match &inst.operation {
            Operation::Return { reply, .. } => {
                // Early return directly at the end of this arm.
                if idx + 1 != end {
                    return None;
                }
                return Some(map[*reply]);
            }
            Operation::If(cond) => {
                let (else_idx, end_if_idx) = if_match[idx]?;
                let then_has_ret = range_has_return(function, idx + 1, else_idx);
                let else_has_ret = range_has_return(function, else_idx + 1, end_if_idx);
                if !then_has_ret && !else_has_ret {
                    // Normal non-returning branch; copy verbatim up through EndIf.
                    while idx <= end_if_idx {
                        let cur = &function.instructions[idx];
                        let remapped = super::remap_operation(&cur.operation, map);
                        let new_idx = out.len();
                        out.push(Instruction {
                            ty: cur.ty,
                            source: cur.source,
                            operation: remapped,
                        });
                        map[idx] = new_idx;
                        idx += 1;
                    }
                    continue;
                }

                // A branch containing `Return` must have a dead `EndIf` merge
                // (and no extra phi outputs) so we can pull the continuation
                // `[end_if_idx + 1 .. end)` into the non-returning arm(s).
                let Operation::EndIf(ref else_vals) = function.instructions[end_if_idx].operation
                else {
                    return None;
                };
                if else_vals.len() != 1 || used[end_if_idx] {
                    return None;
                }
                // Check that neither arm has extra instructions after a Return
                // and that no nested `If` inside the returning arm leaves a
                // dangling non-return fallthrough unless it can absorb the rest.
                let new_cond = map[*cond];
                let if_pos = out.len();
                out.push(Instruction {
                    ty: inst.ty,
                    source: inst.source,
                    operation: Operation::If(new_cond),
                });
                map[idx] = if_pos;

                let cont_start = end_if_idx + 1;
                let mut then_map = map.to_vec();
                let then_res = if then_has_ret {
                    // Must end with a Return (possibly via nested guard).
                    if range_ends_with_return(function, idx + 1, else_idx) {
                        rewrite_range(
                            function,
                            idx + 1,
                            else_idx,
                            tail_reply,
                            reply_ty,
                            if_match,
                            used,
                            &mut then_map,
                            out,
                        )?
                    } else {
                        return None;
                    }
                } else {
                    // Emit then-arm body, then splice the continuation into it.
                    emit_plain_range(function, idx + 1, else_idx, &mut then_map, out)?;
                    rewrite_range(
                        function,
                        cont_start,
                        end,
                        tail_reply,
                        reply_ty,
                        if_match,
                        used,
                        &mut then_map,
                        out,
                    )?
                };

                let else_pos = out.len();
                out.push(Instruction {
                    ty: function.instructions[else_idx].ty,
                    source: function.instructions[else_idx].source,
                    operation: Operation::Else(vec![then_res]),
                });
                map[else_idx] = else_pos;

                let mut else_map = map.to_vec();
                let else_res = if else_has_ret {
                    if range_ends_with_return(function, else_idx + 1, end_if_idx) {
                        rewrite_range(
                            function,
                            else_idx + 1,
                            end_if_idx,
                            tail_reply,
                            reply_ty,
                            if_match,
                            used,
                            &mut else_map,
                            out,
                        )?
                    } else {
                        return None;
                    }
                } else {
                    emit_plain_range(function, else_idx + 1, end_if_idx, &mut else_map, out)?;
                    rewrite_range(
                        function,
                        cont_start,
                        end,
                        tail_reply,
                        reply_ty,
                        if_match,
                        used,
                        &mut else_map,
                        out,
                    )?
                };

                let end_pos = out.len();
                out.push(Instruction {
                    ty: reply_ty,
                    source: function.instructions[end_if_idx].source,
                    operation: Operation::EndIf(vec![else_res]),
                });
                map[end_if_idx] = end_pos;
                return Some(end_pos);
            }
            Operation::Else(_) | Operation::EndIf(_) => return None,
            _ => {
                let remapped = super::remap_operation(&inst.operation, map);
                let new_idx = out.len();
                out.push(Instruction {
                    ty: inst.ty,
                    source: inst.source,
                    operation: remapped,
                });
                map[idx] = new_idx;
                idx += 1;
            }
        }
    }
    Some(map[tail_reply])
}

fn emit_plain_range(
    function: &Function,
    start: usize,
    end: usize,
    map: &mut [usize],
    out: &mut Vec<Instruction>,
) -> Option<()> {
    for idx in start..end {
        let inst = &function.instructions[idx];
        if matches!(inst.operation, Operation::Return { .. }) {
            return None;
        }
        let remapped = super::remap_operation(&inst.operation, map);
        let new_idx = out.len();
        out.push(Instruction {
            ty: inst.ty,
            source: inst.source,
            operation: remapped,
        });
        map[idx] = new_idx;
    }
    Some(())
}

fn range_has_return(function: &Function, start: usize, end: usize) -> bool {
    function.instructions[start..end]
        .iter()
        .any(|inst| matches!(inst.operation, Operation::Return { .. }))
}

fn range_ends_with_return(function: &Function, start: usize, end: usize) -> bool {
    end > start
        && matches!(
            function.instructions[end - 1].operation,
            Operation::Return { .. }
        )
}
