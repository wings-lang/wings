use wings_ir::{Comparison, Function, Operation};

pub(crate) fn guarded_read(body: &Function, index: usize) -> bool {
    let instructions = &body.instructions;
    let (buffer, offset, width) = match instructions[index].operation {
        Operation::ByteAt(buffer, offset) => (buffer, offset, 1),
        Operation::ReadI64Be(buffer, offset) => (buffer, offset, 8),
        _ => return false,
    };
    let Operation::Constant(start) = instructions[offset].operation else {
        return false;
    };
    let Some(end) = start.checked_add(width).filter(|_| start >= 0) else {
        return false;
    };
    for previous in instructions[..index].iter().rev().take(32) {
        match previous.operation {
            Operation::If(condition) => {
                let Operation::Compare(comparison, left, right) = instructions[condition].operation
                else {
                    return false;
                };
                let (Operation::BytesLen(source), Operation::Constant(limit)) = (
                    &instructions[left].operation,
                    &instructions[right].operation,
                ) else {
                    return false;
                };
                return *source == buffer
                    && match comparison {
                        Comparison::Equal | Comparison::GreaterEqual => *limit >= end,
                        Comparison::Greater => *limit >= end - 1,
                        _ => false,
                    };
            }
            Operation::Else(_)
            | Operation::EndIf(_)
            | Operation::Loop(_)
            | Operation::While(..)
            | Operation::EndLoop(_)
            | Operation::Continue(_)
            | Operation::Break(_)
            | Operation::Return { .. } => return false,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use wings_abi::ValueType::{Bool, BytesRef, Int, Unit};
    use wings_ir::Instruction;

    #[test]
    fn guard_requires_same_handle_checked_range_and_dominating_arm() {
        let inst = |ty, operation| Instruction { ty, operation };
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
}
