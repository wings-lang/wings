use super::*;
use wings_abi::ValueType::{Bool, BytesRef, Int, RecordRef, Unit};
use wings_ir::Operator;

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction { ty, operation }
}

fn int(operation: Operation) -> Instruction {
    inst(Int, operation)
}

fn pair(first: usize, second: usize) -> Instruction {
    inst(
        RecordRef(0),
        Operation::RecordNew {
            schema: 0,
            arguments: vec![first, second],
        },
    )
}

fn caller(value: i64) -> Function {
    Function {
        instructions: vec![
            int(Operation::Argument(0)),
            int(Operation::Constant(value)),
            pair(0, 1),
            int(Operation::Call {
                function: 0,
                arguments: vec![2, 1],
            }),
        ],
        state: 0,
        reply: 3,
    }
}

fn helper() -> Procedure {
    Procedure {
        name: "pick".into(),
        parameters: vec![("pair".into(), RecordRef(0)), ("width".into(), Int)],
        result: Int,
        function: Function {
            instructions: vec![
                inst(RecordRef(0), Operation::Argument(0)),
                int(Operation::Argument(1)),
                int(Operation::RecordField { value: 0, field: 0 }),
                int(Operation::Binary(Operator::Add, 2, 1)),
            ],
            state: 3,
            reply: 3,
        },
    }
}

#[test]
fn projects_one_field_and_folds_only_agreed_constants() {
    let mut procedures = [helper()];
    let mut init = caller(7);
    let mut handlers = [caller(7)];
    optimize(&mut procedures, &mut init, &mut handlers);
    assert_eq!(procedures[0].parameters[0].1, Int);
    let instructions = &procedures[0].function.instructions;
    assert!(matches!(instructions[1].operation, Operation::Constant(7)));
    assert!(matches!(instructions[2].operation, Operation::Argument(0)));
    for body in [&init, &handlers[0]] {
        assert_eq!(body.root_plan().capacity, 0);
        assert!(
            matches!(&body.instructions[3].operation, Operation::Call { arguments, .. } if arguments == &[0, 1])
        );
    }
}

#[test]
fn mixed_origins_and_multiple_fields_prevent_specialization() {
    let mut procedures = [helper()];
    let mut init = caller(1);
    init.instructions[2].operation = Operation::Argument(1);
    optimize(&mut procedures, &mut init, &mut [caller(2)]);
    assert_eq!(procedures[0].parameters[0].1, RecordRef(0));
    assert!(matches!(
        procedures[0].function.instructions[1].operation,
        Operation::Argument(1)
    ));
    let mut both = helper();
    both.function
        .instructions
        .push(int(Operation::RecordField { value: 0, field: 1 }));
    assert_eq!(projections(&both)[0], Some(Input::Unknown));
}

#[test]
fn retains_constructor_when_another_use_escapes() {
    let mut init = caller(4);
    init.state = 2;
    optimize(&mut [helper()], &mut init, &mut []);
    assert!(matches!(
        init.instructions[2].operation,
        Operation::RecordNew { .. }
    ));
    assert!(
        matches!(&init.instructions[3].operation, Operation::Call { arguments, .. } if arguments == &[0, 1])
    );
}

#[test]
fn projects_secondary_phi_without_dropping_fallible_field_evaluation() {
    let mut body = Function {
        instructions: vec![
            inst(Bool, Operation::Argument(0)),
            int(Operation::Argument(1)),
            int(Operation::Constant(1)),
            inst(Unit, Operation::If(0)),
            int(Operation::Binary(Operator::Divide, 2, 1)),
            pair(1, 4),
            inst(Unit, Operation::Else(vec![2, 5])),
            pair(2, 1),
            int(Operation::EndIf(vec![1, 7])),
            inst(RecordRef(0), Operation::PhiValue(1)),
            int(Operation::RecordField { value: 9, field: 0 }),
        ],
        state: 8,
        reply: 10,
    };
    let mut escaped = body.clone();
    escaped.state = 9;
    optimize(&mut [], &mut escaped, &mut []);
    assert_eq!(escaped.instructions[9].ty, RecordRef(0));
    optimize(&mut [], &mut body, &mut []);
    assert_eq!(body.reply, 9);
    assert_eq!(body.instructions[9].ty, Int);
    assert_eq!(body.root_plan().capacity, 0);
    assert!(matches!(
        body.instructions[4].operation,
        Operation::Binary(Operator::Divide, ..)
    ));
    assert!(matches!(&body.instructions[6].operation, Operation::Else(regs) if regs == &[2, 1]));
    assert!(matches!(&body.instructions[8].operation, Operation::EndIf(regs) if regs == &[1, 2]));
}

#[test]
fn borrow_summary_rejects_returns_writes_and_forwarded_arguments() {
    let mut proc = helper();
    proc.parameters[0].1 = BytesRef;
    proc.function.instructions[0].ty = BytesRef;
    proc.function.instructions[2] = int(Operation::ByteAt(0, 1));
    assert_eq!(borrowed_parameters(&proc, &[]), 1);
    let leaf = proc.clone();
    proc.function.reply = 0;
    assert_eq!(borrowed_parameters(&proc, &[]), 0);
    proc.function.reply = 3;
    for operation in [
        Operation::ReplaceByte([0, 1, 1]),
        Operation::Call {
            function: 0,
            arguments: vec![0, 1],
        },
    ] {
        proc.function.instructions[2].operation = operation;
        assert_eq!(borrowed_parameters(&proc, &[]), 0);
    }
    assert_eq!(&*borrow_summary(std::slice::from_ref(&proc)), &[0]);
    proc.function.instructions[2].operation = Operation::Call {
        function: 1,
        arguments: vec![0, 1],
    };
    assert_eq!(&*borrow_summary(&[proc, leaf]), &[1, 1]);
}

#[test]
fn literal_reads_fold_exact_ranges_and_leave_faults_to_the_vm() {
    let mut body = Function {
        instructions: vec![
            inst(
                BytesRef,
                Operation::BytesLiteral((-7i64).to_be_bytes().to_vec()),
            ),
            int(Operation::Constant(0)),
            int(Operation::Constant(1)),
            int(Operation::Constant(-1)),
            int(Operation::Constant(i64::MAX)),
            int(Operation::BytesLen(0)),
            int(Operation::ByteAt(0, 1)),
            int(Operation::ReadI64Be(0, 1)),
            int(Operation::ReadI64Be(0, 2)),
            int(Operation::ByteAt(0, 3)),
            int(Operation::ReadI64Be(0, 4)),
        ],
        state: 1,
        reply: 7,
    };
    crate::constfold::optimize_function(&mut body);
    for (index, expected) in [(5, 8), (6, 255), (7, -7)] {
        assert!(
            matches!(body.instructions[index].operation, Operation::Constant(value) if value == expected)
        );
    }
    assert!(
        body.instructions[8..]
            .iter()
            .all(|inst| !matches!(inst.operation, Operation::Constant(_)))
    );
}
