use super::{Function, Operation, resolve};

pub(super) fn read_back(
    body: &Function,
    forwarded: &[Option<usize>],
    source: usize,
    offset: usize,
    word: bool,
) -> Option<usize> {
    let write = &body.instructions[source].operation;
    let [_, written, data] = match (word, write) {
        (false, Operation::ReplaceByte(args)) | (true, Operation::ReplaceI64Be(args)) => *args,
        _ => return None,
    };
    let written = resolve(forwarded, written);
    let same = written == offset
        || matches!(
            (&body.instructions[written].operation, &body.instructions[offset].operation),
            (Operation::Constant(left), Operation::Constant(right)) if left == right
        );
    same.then(|| resolve(forwarded, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sra::RecordAnalysis;
    use wings_abi::ValueType::{BytesRef, Int};
    use wings_ir::Instruction;

    #[test]
    fn read_back_requires_matching_width_offset_and_snapshot() {
        let int = |operation| Instruction {
            ty: Int,
            operation,
            source: None,
        };
        let bytes = |operation| Instruction {
            ty: BytesRef,
            source: None,
            operation,
        };
        let body = Function {
            instructions: vec![
                bytes(Operation::State),
                int(Operation::Constant(0)),
                int(Operation::Argument(0)),
                bytes(Operation::ReplaceByte([0, 1, 2])),
                int(Operation::Constant(0)),
                int(Operation::ByteAt(3, 4)),
                int(Operation::ReadI64Be(3, 4)),
                int(Operation::ByteAt(0, 4)),
                int(Operation::Argument(1)),
                bytes(Operation::ReplaceI64Be([3, 8, 2])),
                int(Operation::ReadI64Be(9, 8)),
                int(Operation::ReadI64Be(9, 4)),
                int(Operation::ByteAt(9, 8)),
            ],
            state: 9,
            reply: 10,
        };
        let result = RecordAnalysis::analyze(&body);
        assert_eq!(result.forwarded[5], Some(2));
        assert_eq!(result.forwarded[10], Some(2));
        for index in [3, 6, 7, 9, 11, 12] {
            assert!(!result.is_no_op_heap(index));
        }
    }
}
