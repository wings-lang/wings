use wings_abi::ValueType;
use wings_ir::{Comparison, Function, Instruction, Operation, Operator};

/// Runs constant folding and constant-branch pruning to a fixed point so folded
/// comparisons eliminate unreachable `if`/`else` arms and newly exposed scalar
/// constants propagate into downstream arithmetic, SRA, and `DirectSummary`.
pub(crate) fn optimize_function(function: &mut Function) {
    fold_constants(function);
    while prune_constant_branches(function) {
        fold_constants(function);
    }
}

/// In-place intraprocedural constant folding for pure scalar arithmetic and
/// comparisons.
///
/// Operations that would fault at runtime (integer overflow or division by
/// zero) are deliberately left untouched so runtime fault codes remain exact.
/// Instruction indices and total step counts are preserved identically.
pub(crate) fn fold_constants(function: &mut Function) {
    let mut known: Vec<Option<i64>> = vec![None; function.instructions.len()];
    let mut branch_stack: Vec<Option<Vec<usize>>> = Vec::new();
    for index in 0..function.instructions.len() {
        let folded = match function.instructions[index].operation {
            Operation::Constant(value) => {
                // Float constants carry bit patterns, not integers: they must
                // never feed integer folding below.
                if function.instructions[index].ty != ValueType::Float {
                    known[index] = Some(value);
                }
                None
            }
            Operation::NullPid | Operation::NullRequestId => {
                known[index] = Some(0);
                None
            }
            Operation::Negate(operand) => known[operand].and_then(i64::checked_neg),
            Operation::Binary(operator, left, right) => match (known[left], known[right]) {
                (Some(lv), Some(rv)) => match operator {
                    Operator::Add => lv.checked_add(rv),
                    Operator::Subtract => lv.checked_sub(rv),
                    Operator::Multiply => lv.checked_mul(rv),
                    Operator::Divide => {
                        if rv != 0 && !(lv == i64::MIN && rv == -1) {
                            lv.checked_div(rv)
                        } else {
                            None
                        }
                    }
                    Operator::Remainder => {
                        if rv != 0 && !(lv == i64::MIN && rv == -1) {
                            lv.checked_rem(rv)
                        } else {
                            None
                        }
                    }
                    Operator::BitAnd => Some(lv & rv),
                    Operator::BitOr => Some(lv | rv),
                    Operator::BitXor => Some(lv ^ rv),
                    Operator::Shl => (0..64).contains(&rv).then(|| lv.wrapping_shl(rv as u32)),
                    Operator::Shr => (0..64).contains(&rv).then(|| lv.wrapping_shr(rv as u32)),
                },
                _ => None,
            },
            Operation::Compare(comparison, left, right) => {
                if function.instructions[left].ty == ValueType::Float {
                    // IEEE-754 semantics are not integer identity: NaN compares
                    // unequal to itself, so neither the same-register shortcut
                    // nor bit-pattern folding is valid here.
                    None
                } else if left == right {
                    let result = matches!(
                        comparison,
                        Comparison::Equal | Comparison::LessEqual | Comparison::GreaterEqual
                    );
                    Some(i64::from(result))
                } else {
                    match (known[left], known[right]) {
                        (Some(lv), Some(rv)) => {
                            let result = match comparison {
                                Comparison::Equal => lv == rv,
                                Comparison::NotEqual => lv != rv,
                                Comparison::Less => lv < rv,
                                Comparison::LessEqual => lv <= rv,
                                Comparison::Greater => lv > rv,
                                Comparison::GreaterEqual => lv >= rv,
                            };
                            Some(i64::from(result))
                        }
                        _ => None,
                    }
                }
            }
            Operation::IsEmptyInts(value) => match function.instructions[value].operation {
                Operation::EmptyInts => Some(1),
                Operation::PrependInt(_, _) | Operation::PrependRef(_, _) => Some(0),
                _ => None,
            },
            Operation::BytesLen(source) => match &function.instructions[source].operation {
                Operation::BytesLiteral(bytes) => Some(bytes.len() as i64),
                _ => None,
            },
            Operation::StringLen(source) => match &function.instructions[source].operation {
                Operation::StringLiteral(text) => Some(text.chars().count() as i64),
                _ => None,
            },
            Operation::EqualStrings(left, right) => {
                if left == right {
                    Some(1)
                } else {
                    match (
                        string_literal(&function.instructions[left].operation),
                        string_literal(&function.instructions[right].operation),
                    ) {
                        (Some(left), Some(right)) => Some(i64::from(left == right)),
                        _ => None,
                    }
                }
            }
            Operation::StringAt(source, index) => match &function.instructions[source].operation {
                Operation::StringLiteral(text) => known[index].and_then(|index| {
                    let index = usize::try_from(index).ok()?;
                    text.chars().nth(index).map(|ch| i64::from(ch as u32))
                }),
                _ => None,
            },
            Operation::ByteAt(source, offset) | Operation::ReadI64Be(source, offset) => {
                let word = matches!(
                    function.instructions[index].operation,
                    Operation::ReadI64Be(..)
                );
                known[offset].and_then(|offset| {
                    let start = usize::try_from(offset).ok()?;
                    let end = start.checked_add(if word { 8 } else { 1 })?;
                    let Operation::BytesLiteral(bytes) = &function.instructions[source].operation
                    else {
                        return None;
                    };
                    let slice = bytes.get(start..end)?;
                    if word {
                        Some(i64::from_be_bytes(slice.try_into().ok()?))
                    } else {
                        Some(i64::from(slice[0]))
                    }
                })
            }
            Operation::If(_) => {
                branch_stack.push(None);
                None
            }
            Operation::Else(ref then_values) => {
                if let Some(slot) = branch_stack.last_mut() {
                    *slot = Some(then_values.clone());
                }
                None
            }
            Operation::EndIf(ref else_values) => {
                if let Some(Some(then_values)) = branch_stack.pop() {
                    for (offset, (&t_reg, &e_reg)) in
                        then_values.iter().zip(else_values.iter()).enumerate()
                    {
                        if let (Some(tv), Some(ev)) = (known[t_reg], known[e_reg])
                            && tv == ev
                            && index + offset < known.len()
                        {
                            known[index + offset] = Some(tv);
                        }
                    }
                }
                None
            }
            _ => None,
        };
        if let Some(value) = folded {
            function.instructions[index].operation = Operation::Constant(value);
            known[index] = Some(value);
        }
    }
}

fn string_literal(operation: &Operation) -> Option<&str> {
    match operation {
        Operation::StringLiteral(text) => Some(text),
        _ => None,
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
