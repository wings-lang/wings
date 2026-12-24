use wings_abi::ValueType;
use wings_ir::{Function, Instruction, Operation};

mod ops;
use ops::Folded;

/// Runs constant folding and constant-branch pruning to a fixed point so folded
/// comparisons eliminate unreachable `if`/`else` arms and newly exposed scalar
/// constants propagate into downstream arithmetic, SRA, and `DirectSummary`.
pub(crate) fn optimize_function(function: &mut Function) {
    fold_constants(function);
    while prune_constant_branches(function) {
        fold_constants(function);
    }
}

/// In-place intraprocedural constant folding for pure scalar arithmetic,
/// comparisons, literals, and pure standard-library operations.
///
/// Operations that would fault at runtime (integer overflow, division by zero,
/// out-of-bounds reads, invalid UTF-8, or size limits) are deliberately left
/// untouched so runtime fault codes remain exact. Instruction indices and total
/// step counts are preserved identically.
pub(crate) fn fold_constants(function: &mut Function) {
    let mut known: Vec<Option<i64>> = vec![None; function.instructions.len()];
    let mut float_known: Vec<Option<f64>> = vec![None; function.instructions.len()];
    let mut branch_stack: Vec<Option<Vec<usize>>> = Vec::new();
    for index in 0..function.instructions.len() {
        match &function.instructions[index].operation {
            Operation::Constant(value) => {
                if function.instructions[index].ty == ValueType::Float {
                    float_known[index] = Some(f64::from_bits(*value as u64));
                } else {
                    known[index] = Some(*value);
                }
                continue;
            }
            Operation::NullPid | Operation::NullRequestId => {
                known[index] = Some(0);
                continue;
            }
            Operation::If(_) => {
                branch_stack.push(None);
                continue;
            }
            Operation::Else(then_values) => {
                if let Some(slot) = branch_stack.last_mut() {
                    *slot = Some(then_values.clone());
                }
                continue;
            }
            Operation::EndIf(else_values) => {
                if let Some(Some(then_values)) = branch_stack.pop() {
                    for (offset, (&t_reg, &e_reg)) in
                        then_values.iter().zip(else_values.iter()).enumerate()
                    {
                        if index + offset >= known.len() {
                            break;
                        }
                        let merged = index + offset;
                        if let (Some(tv), Some(ev)) = (known[t_reg], known[e_reg])
                            && tv == ev
                        {
                            known[merged] = Some(tv);
                        }
                        if let (Some(tv), Some(ev)) = (float_known[t_reg], float_known[e_reg])
                            && tv.to_bits() == ev.to_bits()
                        {
                            float_known[merged] = Some(tv);
                        }
                    }
                }
                continue;
            }
            _ => {}
        }
        let Some(folded) = ops::fold_operation(&function.instructions, index, &known, &float_known)
        else {
            continue;
        };
        match folded {
            Folded::Int(value) => {
                function.instructions[index].operation = Operation::Constant(value);
                known[index] = Some(value);
            }
            Folded::Float(value) => {
                function.instructions[index].operation =
                    Operation::Constant(value.to_bits() as i64);
                float_known[index] = Some(value);
            }
            Folded::String(text) => {
                function.instructions[index].operation = Operation::StringLiteral(text);
            }
            Folded::Bytes(bytes) => {
                function.instructions[index].operation = Operation::BytesLiteral(bytes);
            }
        }
    }
}

/// Eliminates structured `If`..`Else`..`EndIf` regions whose condition is a
/// compile-time `Constant` (keeping only the live arm) or whose two empty arms
/// yield identical register vectors. Returns `true` if any branch was pruned.
pub(crate) fn prune_constant_branches(function: &mut Function) -> bool {
    let len = function.instructions.len();
    let bounds = compute_branch_bounds(function);
    let mut has_candidate = false;
    for (index, &branch_bounds) in bounds.iter().enumerate() {
        if let Operation::If(cond) = function.instructions[index].operation
            && (matches!(
                function.instructions[cond].operation,
                Operation::Constant(_)
            ) || is_trivial_identical_branch(function, index, branch_bounds))
        {
            has_candidate = true;
            break;
        }
    }
    if !has_candidate {
        return false;
    }

    let mut out = Vec::with_capacity(len);
    let mut map = vec![0usize; len];
    let mut pruned = false;
    let mut index = 0usize;

    while index < len {
        if let Operation::If(cond) = function.instructions[index].operation {
            let taken = match function.instructions[cond].operation {
                Operation::Constant(value) => Some(value != 0),
                _ if is_trivial_identical_branch(function, index, bounds[index]) => Some(true),
                _ => None,
            };
            if let Some(take_then) = taken
                && let Some((else_idx, endif_idx)) = bounds[index]
            {
                let Operation::Else(ref then_values) = function.instructions[else_idx].operation
                else {
                    unreachable!();
                };
                let Operation::EndIf(ref else_values) = function.instructions[endif_idx].operation
                else {
                    unreachable!();
                };
                let arity = else_values.len();
                if take_then {
                    for cur in (index + 1)..else_idx {
                        let inst = &function.instructions[cur];
                        let remapped = crate::inline::remap_operation(&inst.operation, &map);
                        map[cur] = out.len();
                        out.push(Instruction {
                            ty: inst.ty,
                            source: inst.source,
                            operation: remapped,
                        });
                    }
                    for (offset, &src) in then_values.iter().enumerate() {
                        map[endif_idx + offset] = map[src];
                    }
                } else {
                    for cur in (else_idx + 1)..endif_idx {
                        let inst = &function.instructions[cur];
                        let remapped = crate::inline::remap_operation(&inst.operation, &map);
                        map[cur] = out.len();
                        out.push(Instruction {
                            ty: inst.ty,
                            source: inst.source,
                            operation: remapped,
                        });
                    }
                    for (offset, &src) in else_values.iter().enumerate() {
                        map[endif_idx + offset] = map[src];
                    }
                }
                pruned = true;
                index = endif_idx + arity;
                continue;
            }
        }
        let inst = &function.instructions[index];
        let remapped = crate::inline::remap_operation(&inst.operation, &map);
        map[index] = out.len();
        out.push(Instruction {
            ty: inst.ty,
            source: inst.source,
            operation: remapped,
        });
        index += 1;
    }

    if pruned {
        function.state = map[function.state];
        function.reply = map[function.reply];
        function.instructions = out;
    }
    pruned
}

fn compute_branch_bounds(function: &Function) -> Vec<Option<(usize, usize)>> {
    let mut bounds = vec![None; function.instructions.len()];
    let mut stack: Vec<(usize, Option<usize>)> = Vec::new();
    for (idx, inst) in function.instructions.iter().enumerate() {
        match inst.operation {
            Operation::If(_) => stack.push((idx, None)),
            Operation::Else(_) => {
                if let Some((_, else_slot)) = stack.last_mut()
                    && else_slot.is_none()
                {
                    *else_slot = Some(idx);
                }
            }
            Operation::EndIf(_) => {
                if let Some((if_idx, Some(else_idx))) = stack.pop() {
                    bounds[if_idx] = Some((else_idx, idx));
                }
            }
            _ => {}
        }
    }
    bounds
}

fn is_trivial_identical_branch(
    function: &Function,
    if_idx: usize,
    bounds: Option<(usize, usize)>,
) -> bool {
    let Some((else_idx, endif_idx)) = bounds else {
        return false;
    };
    if else_idx != if_idx + 1 || endif_idx != else_idx + 1 {
        return false;
    }
    match (
        &function.instructions[else_idx].operation,
        &function.instructions[endif_idx].operation,
    ) {
        (Operation::Else(then_vals), Operation::EndIf(else_vals)) => then_vals == else_vals,
        _ => false,
    }
}

#[cfg(test)]
mod constfold_tests;
#[cfg(test)]
mod ops_tests;
