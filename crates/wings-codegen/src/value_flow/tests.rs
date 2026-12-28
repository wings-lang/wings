use super::*;
use wings_abi::ValueType::{Bool, BytesRef, Float, Int, RecordRef, StringRef, Unit};
use wings_ir::{Operator, SendTarget};

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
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
        source_line: None,
    }
}

#[test]
fn bounded_evaluation_preserves_faults_effects_and_recursive_calls() {
    let call = |function| {
        int(Operation::Call {
            function,
            arguments: vec![0],
        })
    };
    let mut leaf = helper();
    leaf.parameters = vec![("arg".into(), Int)];
    leaf.function = Function {
        instructions: vec![
            int(Operation::Argument(0)),
            int(Operation::Constant(2)),
            int(Operation::Binary(Operator::Multiply, 0, 1)),
        ],
        state: 2,
        reply: 2,
    };
    let mut nested = leaf.clone();
    nested.function.instructions[1] = call(0);
    nested.function.state = nested.function.instructions.len();
    nested
        .function
        .instructions
        .push(inst(Unit, Operation::Constant(0)));
    let mut caller = Function {
        instructions: vec![int(Operation::Constant(3)), call(1)],
        state: 1,
        reply: 1,
    };
    evaluate::fold_calls(&[leaf.clone(), nested.clone()], &mut caller);
    assert!(matches!(
        caller.instructions[1].operation,
        Operation::Constant(18)
    ));
    for invalid in [
        int(Operation::Binary(Operator::Divide, 0, 3)),
        call(1),
        int(Operation::State),
        int(Operation::Binary(Operator::Add, 0, 4)),
    ] {
        let mut bad = leaf.clone();
        bad.function.instructions.extend([
            int(Operation::Constant(0)),
            int(Operation::Constant(i64::MAX)),
            invalid,
        ]);
        caller.instructions[1] = call(1);
        evaluate::fold_calls(&[bad, nested.clone()], &mut caller);
        assert!(matches!(
            caller.instructions[1].operation,
            Operation::Call { .. }
        ));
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
    let mask = |procedure: &Procedure| CallPlan::new(std::slice::from_ref(procedure)).borrowed[0];
    assert_eq!(mask(&proc), 1);
    let leaf = proc.clone();
    proc.function.reply = 0;
    assert_eq!(mask(&proc), 0);
    proc.function.reply = 3;
    for operation in [
        Operation::ReplaceByte([0, 1, 1]),
        Operation::Call {
            function: 0,
            arguments: vec![0, 1],
        },
    ] {
        proc.function.instructions[2].operation = operation;
        assert_eq!(mask(&proc), 0);
    }
    assert!(
        CallPlan::new(std::slice::from_ref(&proc))
            .callee_order
            .is_empty()
    );
    proc.function.instructions[2].operation = Operation::Call {
        function: 1,
        arguments: vec![0, 1],
    };
    assert_eq!(&*CallPlan::new(&[proc, leaf]).borrowed, &[1, 1]);
}

#[test]
fn slot_borrows_follow_long_chains_but_not_allocation_or_recursion() {
    let mut chain = vec![helper(); 12];
    for (index, procedure) in chain.iter_mut().take(11).enumerate() {
        procedure.function.instructions[2].operation = Operation::Call {
            function: index + 1,
            arguments: vec![0, 1],
        };
    }
    let plan = CallPlan::new(&chain);
    assert_eq!(plan.callee_order, (0..12).rev().collect::<Vec<_>>());
    assert_eq!(&*plan.borrowed, &[1; 12]);
    chain[11].function.instructions.push(pair(1, 2));
    assert_eq!(&*CallPlan::new(&chain).borrowed, &[0; 12]);
    chain[11].function.instructions.pop();
    chain[11].function.instructions[2].operation = Operation::Call {
        function: 10,
        arguments: vec![0, 1],
    };
    let plan = CallPlan::new(&chain);
    assert_eq!(&*plan.borrowed, &[0; 12]);
    assert_eq!(plan.callee_order, (0..10).rev().collect::<Vec<_>>());
}

#[test]
fn bytes_borrow_requires_all_merged_aliases_to_be_read_only() {
    let mut procedure = helper();
    procedure.parameters = vec![
        ("left".into(), BytesRef),
        ("right".into(), BytesRef),
        ("flag".into(), Bool),
    ];
    procedure.function = Function {
        instructions: vec![
            inst(BytesRef, Operation::Argument(0)),
            inst(BytesRef, Operation::Argument(1)),
            inst(Bool, Operation::Argument(2)),
            inst(Unit, Operation::If(2)),
            inst(Unit, Operation::Else(vec![0])),
            inst(BytesRef, Operation::EndIf(vec![1])),
            int(Operation::BytesLen(5)),
        ],
        state: 6,
        reply: 6,
    };
    let mask = |proc: &Procedure| CallPlan::new(std::slice::from_ref(proc)).borrowed[0];
    assert_eq!(mask(&procedure), 3);
    procedure.function.reply = 5;
    assert_eq!(mask(&procedure), 0);
    procedure.function.reply = 6;
    procedure
        .function
        .instructions
        .push(inst(BytesRef, Operation::ReplaceByte([5, 6, 6])));
    assert_eq!(mask(&procedure), 0);
}

#[test]
fn loop_exit_and_backedge_aliases_obey_borrow_boundaries() {
    let mut procedure = helper();
    procedure.parameters = vec![("input".into(), BytesRef), ("flag".into(), Bool)];
    procedure.function = Function {
        instructions: vec![
            inst(BytesRef, Operation::Argument(0)),
            inst(Bool, Operation::Argument(1)),
            inst(BytesRef, Operation::Loop(vec![0])),
            inst(Unit, Operation::While(1, vec![2])),
            inst(BytesRef, Operation::EndLoop(vec![2])),
            int(Operation::BytesLen(4)),
        ],
        state: 5,
        reply: 5,
    };
    let mask = |proc: &Procedure| CallPlan::new(std::slice::from_ref(proc)).borrowed[0];
    assert_eq!(mask(&procedure), 1);
    procedure.function.reply = 4;
    assert_eq!(mask(&procedure), 0);
}

#[test]
fn escaping_records_survive_reply_and_delivery() {
    for delivery in [false, true] {
        let mut body = caller(7);
        if delivery {
            body.instructions.push(inst(
                Unit,
                Operation::Send {
                    target: SendTarget::SelfActor,
                    handler: 0,
                    arguments: vec![2],
                },
            ));
        } else {
            body.reply = 2;
        }
        optimize(&mut [helper()], &mut body, &mut []);
        assert!(matches!(
            body.instructions[2].operation,
            Operation::RecordNew { .. }
        ));
        assert!(body.root_plan().at[3].contains(&2));
    }
}

#[test]
fn literal_reads_fold_exact_ranges_and_leave_faults_to_the_runtime() {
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

#[test]
fn evaluates_constant_calls_returning_floats_strings_bytes_and_branches() {
    let add = Procedure {
        name: "add".into(),
        parameters: vec![("a".into(), Float), ("b".into(), Float)],
        result: Float,
        function: Function {
            instructions: vec![
                inst(Float, Operation::Argument(0)),
                inst(Float, Operation::Argument(1)),
                inst(Float, Operation::Binary(Operator::Add, 0, 1)),
            ],
            state: 2,
            reply: 2,
        },
        source_line: None,
    };
    let greet = Procedure {
        name: "greet".into(),
        parameters: vec![("name".into(), StringRef)],
        result: StringRef,
        function: Function {
            instructions: vec![
                inst(StringRef, Operation::Argument(0)),
                inst(StringRef, Operation::StringLiteral("!".into())),
                inst(StringRef, Operation::ConcatStrings(0, 1)),
            ],
            state: 2,
            reply: 2,
        },
        source_line: None,
    };
    let hex = Procedure {
        name: "hex".into(),
        parameters: vec![("input".into(), BytesRef)],
        result: StringRef,
        function: Function {
            instructions: vec![
                inst(BytesRef, Operation::Argument(0)),
                inst(
                    StringRef,
                    Operation::Stdlib {
                        function: wings_stdlib::Runtime::Hex,
                        arguments: vec![0],
                    },
                ),
            ],
            state: 1,
            reply: 1,
        },
        source_line: None,
    };
    let choose = Procedure {
        name: "choose".into(),
        parameters: vec![("flag".into(), Bool)],
        result: StringRef,
        function: Function {
            instructions: vec![
                inst(Bool, Operation::Argument(0)),
                inst(Unit, Operation::If(0)),
                inst(StringRef, Operation::StringLiteral("yes".into())),
                inst(Unit, Operation::Else(vec![2])),
                inst(StringRef, Operation::StringLiteral("no".into())),
                inst(StringRef, Operation::EndIf(vec![4])),
            ],
            state: 5,
            reply: 5,
        },
        source_line: None,
    };
    let slice = Procedure {
        name: "slice".into(),
        parameters: vec![
            ("text".into(), StringRef),
            ("start".into(), Int),
            ("length".into(), Int),
        ],
        result: StringRef,
        function: Function {
            instructions: vec![
                inst(StringRef, Operation::Argument(0)),
                inst(Int, Operation::Argument(1)),
                inst(Int, Operation::Argument(2)),
                inst(StringRef, Operation::StringSlice([0, 1, 2])),
            ],
            state: 3,
            reply: 3,
        },
        source_line: None,
    };
    let mut caller = Function {
        instructions: vec![
            inst(Float, Operation::Constant(1.5f64.to_bits() as i64)),
            inst(Float, Operation::Constant(2.25f64.to_bits() as i64)),
            inst(
                Float,
                Operation::Call {
                    function: 0,
                    arguments: vec![0, 1],
                },
            ),
            inst(StringRef, Operation::StringLiteral("hi".into())),
            inst(
                StringRef,
                Operation::Call {
                    function: 1,
                    arguments: vec![3],
                },
            ),
            inst(BytesRef, Operation::BytesLiteral(vec![0x0f, 0xff])),
            inst(
                StringRef,
                Operation::Call {
                    function: 2,
                    arguments: vec![5],
                },
            ),
            inst(Bool, Operation::Constant(0)),
            inst(
                StringRef,
                Operation::Call {
                    function: 3,
                    arguments: vec![7],
                },
            ),
            inst(Int, Operation::Constant(0)),
            inst(Int, Operation::Constant(10)),
            inst(
                StringRef,
                Operation::Call {
                    function: 4,
                    arguments: vec![3, 9, 10],
                },
            ),
        ],
        state: 2,
        reply: 2,
    };
    evaluate::fold_calls(&[add, greet, hex, choose, slice], &mut caller);
    assert!(matches!(
        caller.instructions[2].operation,
        Operation::Constant(value) if value == 3.75f64.to_bits() as i64
    ));
    assert!(
        matches!(&caller.instructions[4].operation, Operation::StringLiteral(text) if text == "hi!")
    );
    assert!(
        matches!(&caller.instructions[6].operation, Operation::StringLiteral(text) if text == "0fff")
    );
    assert!(
        matches!(&caller.instructions[8].operation, Operation::StringLiteral(text) if text == "no")
    );
    // Out-of-bounds slices keep the call so the runtime fault stays exact.
    assert!(matches!(
        caller.instructions[11].operation,
        Operation::Call { .. }
    ));
}
