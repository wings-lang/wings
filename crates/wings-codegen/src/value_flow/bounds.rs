use wings_ir::{Comparison, Function, Operation, Operator};

pub(crate) fn guarded_read(body: &Function, index: usize) -> bool {
    let instructions = &body.instructions;
    let (buffer, offset, width) = match instructions[index].operation {
        Operation::ByteAt(buffer, offset) => (buffer, offset, 1),
        Operation::ReadI64Be(buffer, offset) => (buffer, offset, 8),
        _ => return false,
    };
    let constant_start = match instructions[offset].operation {
        Operation::Constant(start) => {
            let Some(end) = start.checked_add(width).filter(|_| start >= 0) else {
                return false;
            };
            Some(end)
        }
        _ => None,
    };
    let mut nonnegative = constant_start.is_some();
    let mut bounded = false;
    let mut seen_while: Option<usize> = None;
    let mut skip_depth = 0usize;
    for prev_idx in (0..index).rev().take(128) {
        match &instructions[prev_idx].operation {
            Operation::EndIf(_) | Operation::EndLoop(_) => {
                skip_depth += 1;
            }
            Operation::Else(_) => {
                if skip_depth == 0 {
                    // We are inside an `Else` arm, so the enclosing `If` condition
                    // is known to be FALSE, not true. Stop walking past the `Else`
                    // boundary unless we are skipping a nested block.
                    return false;
                }
            }
            Operation::If(condition) => {
                if skip_depth > 0 {
                    skip_depth -= 1;
                    continue;
                }
                let Operation::Compare(comparison, left, right) = instructions[*condition].operation
                else {
                    continue;
                };
                if constant_start.is_none()
                    && nonnegative_guard(body, comparison, left, right, offset)
                {
                    nonnegative = true;
                }
                if let Some(end) = constant_start {
                    if constant_upper_guard(body, comparison, left, right, end, buffer) {
                        bounded = true;
                    }
                } else if variable_upper_guard(body, comparison, left, right, offset, width, buffer)
                {
                    bounded = true;
                }
                if nonnegative && bounded {
                    return true;
                }
            }
            Operation::While(condition, _) => {
                if skip_depth > 0 {
                    continue;
                }
                // Only inspect the innermost enclosing `While` once.
                if seen_while.is_some() {
                    return false;
                }
                seen_while = Some(prev_idx);
                if let Operation::Compare(comparison, left, right) =
                    instructions[*condition].operation
                {
                    if constant_start.is_none()
                        && nonnegative_guard(body, comparison, left, right, offset)
                    {
                        nonnegative = true;
                    }
                    if let Some(end) = constant_start {
                        if constant_upper_guard(body, comparison, left, right, end, buffer) {
                            bounded = true;
                        }
                    } else if variable_upper_guard(
                        body, comparison, left, right, offset, width, buffer,
                    ) {
                        bounded = true;
                    }
                    if nonnegative && bounded {
                        return true;
                    }
                }
            }
            Operation::Loop(initials) => {
                if skip_depth > 0 {
                    skip_depth -= 1;
                    continue;
                }
                let Some(while_idx) = seen_while else {
                    // Inside a loop header (before `While`); do not look past it.
                    return false;
                };
                if !nonnegative
                    && constant_start.is_none()
                    && loop_induction_is_nonnegative(body, prev_idx, while_idx, initials, offset)
                {
                    nonnegative = true;
                }
                if nonnegative && bounded {
                    return true;
                }
                // Do not walk further past the enclosing loop for now.
                return false;
            }
            Operation::Continue { .. } | Operation::Break { .. } | Operation::Return { .. } => {
                if skip_depth == 0 {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

/// Proves that a loop-header phi variable `offset` is non-negative on every
/// iteration of the loop starting at `loop_idx`:
/// 1. `offset` is phi slot `slot` of `Loop(initials)` (`loop_idx` for slot 0, or
///    `loop_idx + slot` where the instruction is `PhiValue(slot)`).
/// 2. Its initial value `initials[slot]` is proven `>= 0` (non-negative constant
///    or dominated by a `>= 0` / `> -1` `If` guard directly before `loop_idx`).
/// 3. Every back-edge into this loop (`EndLoop(vals)` and any matching
///    `Continue { depth, values }` targeting this loop) updates `slot` to
///    `offset + k` with constant `k >= 0` (checked arithmetic in Wings IR traps
///    on signed overflow, so `offset >= 0 && k >= 0` implies `offset + k >= 0`
///    whenever the back-edge executes).
fn loop_induction_is_nonnegative(
    body: &Function,
    loop_idx: usize,
    while_idx: usize,
    initials: &[usize],
    offset: usize,
) -> bool {
    let instructions = &body.instructions;
    let slot = if offset == loop_idx {
        0
    } else if offset > loop_idx
        && offset < while_idx
        && matches!(instructions[offset].operation, Operation::PhiValue(s) if loop_idx + s == offset)
    {
        offset - loop_idx
    } else {
        return false;
    };
    let Some(&init_reg) = initials.get(slot) else {
        return false;
    };
    let init_nonneg = constant(&instructions[init_reg].operation).is_some_and(|v| v >= 0)
        || dominating_nonnegative_before(body, loop_idx, init_reg);
    if !init_nonneg {
        return false;
    }

    // Walk forward from `while_idx + 1` to the matching `EndLoop` and check
    // every back-edge targeting depth 0 (this loop).
    let mut nested_loops = 0usize;
    for inst in &instructions[while_idx + 1..] {
        match &inst.operation {
            Operation::Loop(_) => nested_loops += 1,
            Operation::EndLoop(values) => {
                if nested_loops == 0 {
                    let Some(&next_reg) = values.get(slot) else {
                        return false;
                    };
                    return is_monotone_nonnegative_step(body, next_reg, offset);
                }
                nested_loops -= 1;
            }
            Operation::Continue { depth, values } if *depth == nested_loops => {
                let Some(&next_reg) = values.get(slot) else {
                    return false;
                };
                if !is_monotone_nonnegative_step(body, next_reg, offset) {
                    return false;
                }
            }
            _ => {}
        }
    }
    false
}

fn is_monotone_nonnegative_step(body: &Function, next_reg: usize, offset: usize) -> bool {
    if next_reg == offset {
        return true;
    }
    if constant(&body.instructions[next_reg].operation).is_some_and(|v| v >= 0) {
        return true;
    }
    offset_bound(body, next_reg, offset).is_some()
}

fn dominating_nonnegative_before(body: &Function, limit: usize, reg: usize) -> bool {
    let instructions = &body.instructions;
    for prev in instructions[..limit].iter().rev().take(32) {
        match prev.operation {
            Operation::If(condition) => {
                if let Operation::Compare(cmp, left, right) = instructions[condition].operation
                    && nonnegative_guard(body, cmp, left, right, reg)
                {
                    return true;
                }
            }
            Operation::Else(_)
            | Operation::EndIf(_)
            | Operation::Loop(_)
            | Operation::While(..)
            | Operation::EndLoop(_)
            | Operation::Continue { .. }
            | Operation::Break { .. }
            | Operation::Return { .. } => return false,
            _ => {}
        }
    }
    false
}

fn constant(operation: &Operation) -> Option<i64> {
    match *operation {
        Operation::Constant(value) => Some(value),
        _ => None,
    }
}

fn nonnegative_guard(
    body: &Function,
    comparison: Comparison,
    left: usize,
    right: usize,
    offset: usize,
) -> bool {
    let instructions = &body.instructions;
    let (comparison, constant) = if left == offset {
        (comparison, constant(&instructions[right].operation))
    } else if right == offset {
        let flipped = match comparison {
            Comparison::Less => Comparison::Greater,
            Comparison::LessEqual => Comparison::GreaterEqual,
            Comparison::Greater => Comparison::Less,
            Comparison::GreaterEqual => Comparison::LessEqual,
            other => other,
        };
        (flipped, constant(&instructions[left].operation))
    } else {
        return false;
    };
    match comparison {
        Comparison::GreaterEqual => constant.is_some_and(|value| value >= 0),
        Comparison::Greater => constant.is_some_and(|value| value >= -1),
        _ => false,
    }
}

/// Length-like operand as `len(buffer) - subtracted`.
fn length_bound(body: &Function, register: usize, buffer: usize) -> Option<i64> {
    match body.instructions[register].operation {
        Operation::BytesLen(source) if source == buffer => Some(0),
        Operation::Binary(Operator::Subtract, source, amount) => {
            if let Operation::BytesLen(bytes) = body.instructions[source].operation
                && bytes == buffer
                && let Some(subtracted) = constant(&body.instructions[amount].operation)
                && subtracted >= 0
            {
                Some(subtracted)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Offset operand as `offset + added`.
fn offset_bound(body: &Function, register: usize, offset: usize) -> Option<i64> {
    if register == offset {
        return Some(0);
    }
    let Operation::Binary(Operator::Add, left, right) = body.instructions[register].operation
    else {
        return None;
    };
    let (base, amount) = if left == offset {
        (left, right)
    } else if right == offset {
        (right, left)
    } else {
        return None;
    };
    let added = constant(&body.instructions[amount].operation)?;
    (base == offset && added >= 0).then_some(added)
}

fn constant_upper_guard(
    body: &Function,
    comparison: Comparison,
    left: usize,
    right: usize,
    end: i64,
    buffer: usize,
) -> bool {
    let instructions = &body.instructions;
    let check = |comparison, length, limit| -> bool {
        let Some(subtracted) = length else {
            return false;
        };
        let limit = i128::from(limit);
        let end = i128::from(end);
        let subtracted = i128::from(subtracted);
        match comparison {
            Comparison::GreaterEqual => end <= limit + subtracted,
            Comparison::Greater => end <= limit + subtracted + 1,
            _ => false,
        }
    };
    if let Some(length) = length_bound(body, left, buffer)
        && let Some(limit) = constant(&instructions[right].operation)
    {
        return check(comparison, Some(length), limit);
    }
    if let Some(length) = length_bound(body, right, buffer)
        && let Some(limit) = constant(&instructions[left].operation)
    {
        let flipped = match comparison {
            Comparison::LessEqual => Comparison::GreaterEqual,
            Comparison::Less => Comparison::Greater,
            _ => comparison,
        };
        return check(flipped, Some(length), limit);
    }
    false
}

fn variable_upper_guard(
    body: &Function,
    comparison: Comparison,
    left: usize,
    right: usize,
    offset: usize,
    width: i64,
    buffer: usize,
) -> bool {
    let (comparison, offset_register, length_register) = if offset_bound(body, left, offset)
        .is_some()
        && length_bound(body, right, buffer).is_some()
    {
        (comparison, left, right)
    } else if offset_bound(body, right, offset).is_some()
        && length_bound(body, left, buffer).is_some()
    {
        let flipped = match comparison {
            Comparison::Less => Comparison::Greater,
            Comparison::LessEqual => Comparison::GreaterEqual,
            Comparison::Greater => Comparison::Less,
            Comparison::GreaterEqual => Comparison::LessEqual,
            other => other,
        };
        (flipped, right, left)
    } else {
        return false;
    };
    let Some(added) = offset_bound(body, offset_register, offset) else {
        return false;
    };
    let Some(subtracted) = length_bound(body, length_register, buffer) else {
        return false;
    };
    let width = i128::from(width);
    let span = i128::from(added) + i128::from(subtracted);
    match comparison {
        Comparison::Less | Comparison::Greater => width <= span + 1,
        Comparison::LessEqual | Comparison::GreaterEqual => width <= span,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wings_abi::ValueType::{Bool, BytesRef, Int, Unit};
    use wings_ir::Instruction;

    #[test]
    fn guard_requires_same_handle_checked_range_and_dominating_arm() {
        let inst = |ty, operation| Instruction {
            ty,
            operation,
            source: None,
        };
        let mut body = Function {
            instructions: vec![
                inst(BytesRef, Operation::Argument(0)),
                inst(BytesRef, Operation::Argument(1)),
                inst(Int, Operation::BytesLen(0)),
                inst(Int, Operation::Constant(9)),
                inst(Bool, Operation::Compare(Comparison::GreaterEqual, 2, 3)),
                inst(Unit, Operation::If(4)),
                inst(Int, Operation::Constant(1)),
                inst(Int, Operation::ReadI64Be(0, 6)),
                inst(Int, Operation::ByteAt(1, 6)),
                inst(Unit, Operation::Else(vec![7])),
                inst(Int, Operation::ByteAt(0, 3)),
                inst(Int, Operation::EndIf(vec![10])),
            ],
            state: 11,
            reply: 11,
        };
        assert!(guarded_read(&body, 7));
        assert!(!guarded_read(&body, 8));
        body.instructions[3].operation = Operation::Constant(8);
        assert!(!guarded_read(&body, 7));
        body.instructions[4].operation = Operation::Compare(Comparison::Greater, 2, 3);
        assert!(guarded_read(&body, 7));
        assert!(!guarded_read(&body, 10));
        for offset in [-1, i64::MAX] {
            body.instructions[6].operation = Operation::Constant(offset);
            assert!(!guarded_read(&body, 7));
        }
        body.instructions[6].operation = Operation::Argument(2);
        assert!(!guarded_read(&body, 7));
    }

    #[test]
    fn variable_offset_needs_nonnegative_and_upper_guards() {
        let inst = |ty, operation| Instruction {
            ty,
            operation,
            source: None,
        };
        let body = |nonnegative: bool, upper: Comparison| {
            let mut instructions = vec![
                inst(BytesRef, Operation::Argument(0)),
                inst(Int, Operation::Argument(1)),
                inst(Int, Operation::BytesLen(0)),
                inst(Int, Operation::Constant(0)),
                inst(Bool, Operation::Compare(Comparison::GreaterEqual, 1, 3)),
                inst(Unit, Operation::If(4)),
                inst(Bool, Operation::Compare(upper, 1, 2)),
                inst(Unit, Operation::If(6)),
                inst(Int, Operation::Constant(1)),
                inst(Int, Operation::ByteAt(0, 1)),
                inst(Unit, Operation::Else(vec![8])),
                inst(Int, Operation::Constant(0)),
                inst(Int, Operation::EndIf(vec![11])),
                inst(Unit, Operation::Else(vec![12])),
                inst(Int, Operation::Constant(0)),
                inst(Int, Operation::EndIf(vec![14])),
            ];
            if !nonnegative {
                instructions[4].operation = Operation::Compare(Comparison::Equal, 1, 1);
            }
            Function {
                instructions,
                state: 15,
                reply: 15,
            }
        };
        assert!(guarded_read(&body(true, Comparison::Less), 9));
        assert!(!guarded_read(&body(false, Comparison::Less), 9));
        assert!(!guarded_read(&body(true, Comparison::LessEqual), 9));
        // Without the outer non-negative arm, the read is not guarded.
        let mut missing = body(true, Comparison::Less);
        missing.instructions[4].operation = Operation::Compare(Comparison::Equal, 1, 1);
        assert!(!guarded_read(&missing, 9));
        // A width-8 read requires offset + 8 <= len, not offset < len.
        let mut wide = body(true, Comparison::Less);
        wide.instructions[9].operation = Operation::ReadI64Be(0, 1);
        assert!(!guarded_read(&wide, 9));
    }

    #[test]
    fn variable_offset_accepts_offset_span_and_length_slack() {
        let inst = |ty, operation| Instruction {
            ty,
            operation,
            source: None,
        };
        let body = |extra: bool, comparison: Comparison| {
            let mut instructions = vec![
                inst(BytesRef, Operation::Argument(0)),
                inst(Int, Operation::Argument(1)),
                inst(Int, Operation::BytesLen(0)),
                inst(Int, Operation::Constant(0)),
                inst(Bool, Operation::Compare(Comparison::GreaterEqual, 1, 3)),
                inst(Unit, Operation::If(4)),
                inst(Int, Operation::Constant(7)),
                inst(Int, Operation::Binary(Operator::Add, 1, 6)),
                inst(Int, Operation::Constant(8)),
                inst(Int, Operation::Binary(Operator::Subtract, 2, 8)),
                inst(Bool, Operation::Compare(comparison, 7, 2)),
                inst(Unit, Operation::If(10)),
                inst(Int, Operation::Constant(1)),
                inst(Int, Operation::ReadI64Be(0, 1)),
                inst(Unit, Operation::Else(vec![12])),
                inst(Int, Operation::Constant(0)),
                inst(Int, Operation::EndIf(vec![15])),
                inst(Unit, Operation::Else(vec![16])),
                inst(Int, Operation::Constant(0)),
                inst(Int, Operation::EndIf(vec![18])),
            ];
            if extra {
                instructions[10] = Instruction {
                    ty: Bool,
                    source: None,
                    operation: Operation::Compare(comparison, 1, 9),
                };
            }
            Function {
                instructions,
                state: 19,
                reply: 19,
            }
        };
        // offset + 7 <= len is not enough for a width-8 read.
        assert!(!guarded_read(&body(false, Comparison::LessEqual), 13));
        let mut sufficient = body(false, Comparison::LessEqual);
        sufficient.instructions[6].operation = Operation::Constant(8);
        assert!(guarded_read(&sufficient, 13));
        // offset <= len - 8 and offset < len - 8 both prove offset + 8 <= len.
        assert!(guarded_read(&body(true, Comparison::LessEqual), 13));
        assert!(guarded_read(&body(true, Comparison::Less), 13));
    }

    #[test]
    fn loop_induction_proves_byte_at_and_read_i64_be_bounds() {
        let inst = |ty, operation| Instruction {
            ty,
            operation,
            source: None,
        };
        // i = 0; while i < bytes_len(buf) { byte_at(buf, i); i = i + 1; }
        let make_loop = |init: i64, step: i64, cmp: Comparison, wide: bool, bad_continue: bool| {
            let mut instructions = vec![
                inst(BytesRef, Operation::Argument(0)),      // 0: buf
                inst(Int, Operation::BytesLen(0)),           // 1: len
                inst(Int, Operation::Constant(init)),        // 2: init
                inst(Int, Operation::Constant(step)),        // 3: step
                inst(Int, Operation::Constant(8)),           // 4: 8
                inst(Int, Operation::Binary(Operator::Subtract, 1, 4)), // 5: len - 8
                inst(Int, Operation::Loop(vec![2])),         // 6: i
                inst(
                    Bool,
                    Operation::Compare(cmp, 6, if wide { 5 } else { 1 }),
                ), // 7: cond
                inst(Unit, Operation::While(7, vec![6])),    // 8
                inst(
                    Int,
                    if wide {
                        Operation::ReadI64Be(0, 6)
                    } else {
                        Operation::ByteAt(0, 6)
                    },
                ), // 9: read
                inst(Int, Operation::Binary(Operator::Add, 6, 3)), // 10: i + step
            ];
            if bad_continue {
                instructions.push(inst(Int, Operation::Constant(-1))); // 11
                instructions.push(inst(
                    Unit,
                    Operation::Continue {
                        depth: 0,
                        values: vec![11],
                    },
                )); // 12
            }
            instructions.push(inst(Int, Operation::EndLoop(vec![10])));
            let last = instructions.len() - 1;
            Function {
                instructions,
                state: last,
                reply: last,
            }
        };
        assert!(guarded_read(&make_loop(0, 1, Comparison::Less, false, false), 9));
        assert!(guarded_read(
            &make_loop(0, 8, Comparison::LessEqual, true, false),
            9
        ));
        // Negative initial value or negative step cannot prove i >= 0.
        assert!(!guarded_read(
            &make_loop(-1, 1, Comparison::Less, false, false),
            9
        ));
        assert!(!guarded_read(
            &make_loop(0, -1, Comparison::Less, false, false),
            9
        ));
        // Off-by-one `i <= len` is not guarded for ByteAt.
        assert!(!guarded_read(
            &make_loop(0, 1, Comparison::LessEqual, false, false),
            9
        ));
        // A `continue` resetting `i` to -1 breaks the non-negative invariant.
        assert!(!guarded_read(
            &make_loop(0, 1, Comparison::Less, false, true),
            9
        ));
    }
}
