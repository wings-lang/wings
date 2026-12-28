use std::borrow::Cow;

use wings_abi::MAX_SHADOW_ROOTS;
use wings_ir::{Function, Instruction, Operation, Procedure};

mod early_return;
mod remap;

pub(crate) use remap::remap_operation;

const MAX_INLINE_INSTRUCTIONS: usize = 32;
const MAX_INLINED_FUNCTION_LEN: usize = 1024;
const MAX_INLINE_ROUNDS: usize = 3;

/// Runs bounded bottom-up leaf inlining + constant folding over managed
/// procedures so multi-level helper chains (`handler -> a -> b`) collapse
/// cleanly and non-inlined procedures also benefit from leaf helper inlining.
pub(crate) fn optimize_procedures(procedures: &[Procedure]) -> Vec<Procedure> {
    let mut current: Vec<Procedure> = procedures.to_vec();
    for proc in &mut current {
        crate::constfold::optimize_function(&mut proc.function);
    }
    if current.len() <= 1 {
        return current;
    }
    for _ in 0..MAX_INLINE_ROUNDS {
        let snapshot = current.clone();
        let (own_roots, chain_roots) = procedure_chain_roots(&snapshot);
        let mut changed = false;
        for (idx, proc) in current.iter_mut().enumerate() {
            let before_len = proc.function.instructions.len();
            let max_roots = own_roots[idx];
            let inlined = inline_small_leaf_calls_with_budget(
                &proc.function,
                &snapshot,
                max_roots,
                Some(&chain_roots),
            );
            if inlined.instructions.len() != before_len
                || inlined
                    .instructions
                    .iter()
                    .zip(&proc.function.instructions)
                    .any(|(a, b)| {
                        std::mem::discriminant(&a.operation) != std::mem::discriminant(&b.operation)
                    })
            {
                let mut folded = inlined;
                crate::constfold::optimize_function(&mut folded);
                proc.function = folded;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    current
}

/// Inlines small, straight-line leaf procedures into `caller` so downstream
/// `RecordAnalysis` (SRA) and `DirectSummary` can eliminate temporary structs
/// and managed call frames across helper boundaries.
pub(crate) fn inline_small_leaf_calls(caller: &Function, procedures: &[Procedure]) -> Function {
    inline_small_leaf_calls_with_budget(caller, procedures, MAX_SHADOW_ROOTS, None)
}

fn procedure_chain_roots(procedures: &[Procedure]) -> (Vec<usize>, Vec<usize>) {
    let own: Vec<usize> = procedures
        .iter()
        .map(|proc| proc.function.root_plan().capacity)
        .collect();
    let adjacency: Vec<Vec<usize>> = procedures
        .iter()
        .map(|proc| {
            let mut edges = Vec::new();
            for inst in &proc.function.instructions {
                if let Operation::Call {
                    function: callee_idx,
                    ..
                } = inst.operation
                    && callee_idx < procedures.len()
                {
                    edges.push(callee_idx);
                }
            }
            edges
        })
        .collect();
    let chain = wings_analysis::calls::acyclic_chain_costs(&adjacency, &own)
        .into_iter()
        .map(|cost| cost.min(MAX_SHADOW_ROOTS))
        .collect();
    (own, chain)
}

fn inline_small_leaf_calls_with_budget(
    caller: &Function,
    procedures: &[Procedure],
    max_total_roots: usize,
    cached_chain_roots: Option<&[usize]>,
) -> Function {
    if !caller
        .instructions
        .iter()
        .any(|inst| matches!(inst.operation, Operation::Call { .. }))
    {
        return caller.clone();
    }

    let normalized: Vec<Option<(Cow<'_, Function>, usize)>> = procedures
        .iter()
        .map(|proc| {
            if let Some(expansion) = inline_expansion(&proc.function) {
                return Some((Cow::Borrowed(&proc.function), expansion));
            }
            let rewritten = early_return::rewrite_simple_early_returns(&proc.function)?;
            let expansion = inline_expansion(&rewritten)?;
            Some((Cow::Owned(rewritten), expansion))
        })
        .collect();
    if normalized.iter().all(Option::is_none) {
        return caller.clone();
    }

    let owned_chain_roots;
    let callee_chain_roots = match cached_chain_roots {
        Some(cached) => cached,
        None => {
            owned_chain_roots = procedure_chain_roots(procedures).1;
            &owned_chain_roots
        }
    };

    let caller_plan = caller.root_plan();
    let max_remaining_callee_roots = |func: &Function| {
        func.instructions
            .iter()
            .filter_map(|inst| match inst.operation {
                Operation::Call {
                    function: callee_idx,
                    ..
                } => callee_chain_roots.get(callee_idx).copied(),
                _ => None,
            })
            .max()
            .unwrap_or(0)
    };
    let callee_root_caps: Vec<usize> = normalized
        .iter()
        .map(|entry| {
            entry
                .as_ref()
                .map_or(0, |(func, _)| func.root_plan().capacity)
        })
        .collect();

    // First attempt: inline all eligible call sites whose per-site root estimate
    // (`live_roots_at_site + callee_roots`) stays within budget.
    let mut allowed: Vec<bool> = caller
        .instructions
        .iter()
        .enumerate()
        .map(|(index, instruction)| {
            let Operation::Call {
                function: callee_idx,
                ..
            } = instruction.operation
            else {
                return false;
            };
            let Some(Some(_)) = normalized.get(callee_idx) else {
                return false;
            };
            let live_at_site = caller_plan
                .at
                .get(index)
                .map_or(caller_plan.capacity, Vec::len);
            let combined = live_at_site.saturating_add(callee_root_caps[callee_idx]);
            combined <= max_total_roots && combined <= MAX_SHADOW_ROOTS
        })
        .collect();

    // Materialize candidate, and if exact combined roots exceed the budget,
    // greedily drop the heaviest call site (by estimated root impact) instead of
    // rejecting every call site in the function.
    loop {
        let Some(candidate) = materialize_inlined(caller, &normalized, &allowed) else {
            return caller.clone();
        };
        let remaining = max_remaining_callee_roots(&candidate);
        let candidate_roots = candidate.root_plan().capacity;
        let baseline_total = caller_plan
            .capacity
            .saturating_add(max_remaining_callee_roots(caller));
        let budget_limit = MAX_SHADOW_ROOTS.max(baseline_total);
        if candidate_roots <= max_total_roots
            && candidate_roots.saturating_add(remaining) <= budget_limit
        {
            return candidate;
        }
        // Drop the call site with the largest estimated root contribution.
        let worst_site = allowed
            .iter()
            .enumerate()
            .filter(|&(_, &on)| on)
            .max_by_key(|&(idx, _)| {
                let callee_idx = match caller.instructions[idx].operation {
                    Operation::Call { function, .. } => function,
                    _ => 0,
                };
                let live = caller_plan
                    .at
                    .get(idx)
                    .map_or(caller_plan.capacity, Vec::len);
                (callee_root_caps[callee_idx], live)
            })
            .map(|(idx, _)| idx);
        match worst_site {
            Some(site) => allowed[site] = false,
            None => return caller.clone(),
        }
    }
}

fn materialize_inlined(
    caller: &Function,
    normalized: &[Option<(Cow<'_, Function>, usize)>],
    allowed: &[bool],
) -> Option<Function> {
    let mut out = Vec::with_capacity(caller.instructions.len());
    let mut caller_map = vec![0usize; caller.instructions.len()];
    let mut inlined_any = false;

    for (index, instruction) in caller.instructions.iter().enumerate() {
        if allowed[index]
            && let Operation::Call {
                function: callee_idx,
                ref arguments,
            } = instruction.operation
            && let Some(Some((callee, expansion))) = normalized.get(callee_idx)
        {
            let suffix = caller.instructions.len() - index - 1;
            if out.len() + expansion + suffix <= MAX_INLINED_FUNCTION_LEN {
                let mut callee_map = vec![0usize; callee.instructions.len()];
                for (c_idx, c_inst) in callee.instructions.iter().enumerate() {
                    if let Operation::Argument(arg_idx) = c_inst.operation {
                        callee_map[c_idx] = caller_map[arguments[arg_idx]];
                    } else {
                        let remapped = remap_operation(&c_inst.operation, &callee_map);
                        let new_idx = out.len();
                        out.push(Instruction {
                            ty: c_inst.ty,
                            source: c_inst.source,
                            operation: remapped,
                        });
                        callee_map[c_idx] = new_idx;
                    }
                }
                caller_map[index] = callee_map[callee.reply];
                inlined_any = true;
                continue;
            }
        }
        let remapped = remap_operation(&instruction.operation, &caller_map);
        let new_idx = out.len();
        out.push(Instruction {
            ty: instruction.ty,
            source: instruction.source,
            operation: remapped,
        });
        caller_map[index] = new_idx;
    }

    inlined_any.then(|| Function {
        instructions: out,
        state: caller_map[caller.state],
        reply: caller_map[caller.reply],
    })
}

fn inline_expansion(function: &Function) -> Option<usize> {
    let length = function.instructions.len();
    if length == 0 || length > 2 * MAX_INLINE_INSTRUCTIONS {
        return None;
    }
    let mut expansion = 0;
    let mut cost = 0;
    for instruction in &function.instructions {
        match instruction.operation {
            Operation::Argument(_) => continue,
            Operation::Call { .. }
            | Operation::State
            | Operation::Loop(_)
            | Operation::While(_, _)
            | Operation::EndLoop(_)
            | Operation::Break { .. }
            | Operation::Continue { .. }
            | Operation::Return { .. } => return None,
            Operation::Constant(_)
            | Operation::NullPid
            | Operation::NullRequestId
            | Operation::IntToRequestId(_) => cost += 1,
            Operation::Binary(wings_ir::Operator::Divide | wings_ir::Operator::Remainder, ..) => {
                cost += 4
            }
            ref op if crate::emit::is_pure_scalar(op) => cost += 2,
            _ if length > MAX_INLINE_INSTRUCTIONS => return None,
            _ => {}
        }
        expansion += 1;
    }
    (length <= MAX_INLINE_INSTRUCTIONS || cost <= 2 * MAX_INLINE_INSTRUCTIONS).then_some(expansion)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod remap_tests;
