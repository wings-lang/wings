use super::*;

#[test]
fn direct_entry_absent_for_heap_handler_but_present_for_scalar_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Scalar",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Binary(Operator::Add, 0, 1)),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.handlers.push(handler(
        "Heap",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::ListRef, Operation::EmptyInts),
                int(Operation::Constant(1)),
                instruction(ValueType::ListRef, Operation::PrependInt(2, 1)),
                int(Operation::HeadInt(3)),
            ],
            state: 4,
            reply: 4,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(library_contains(&directory, &direct_handler_symbol(0)));
    assert!(!library_contains(&directory, &direct_handler_symbol(1)));
}

#[test]
fn direct_entry_absent_for_record_replying_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.records = vec![pair_record()];
    program.handlers.push(handler(
        "Make",
        vec![("delta", ValueType::Int)],
        Some(ValueType::RecordRef(0)),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                instruction(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0, 1],
                    },
                ),
                int(Operation::Constant(0)),
            ],
            state: 3,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(!library_contains(&directory, &direct_handler_symbol(0)));
}

#[test]
fn builds_long_straight_line_scalar_chain_crossing_superblock_boundaries() {
    // Exceeds the 32-instruction superblock window with a pure scalar DAG,
    // forcing multiple fast/slow dual-path superblocks plus the tail poll.
    let directory = Directory::new();
    let mut program = program();
    let mut instructions = vec![
        instruction(ValueType::Int, Operation::State),
        int(Operation::Constant(1)),
    ];
    for _ in 0..80 {
        let last = instructions.len() - 1;
        instructions.push(int(Operation::Binary(Operator::Add, last, 1)));
    }
    let last = instructions.len() - 1;
    program.handlers.push(handler(
        "Chain",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions,
            state: 0,
            reply: last,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(library_contains(&directory, &direct_handler_symbol(0)));
}

#[test]
fn builds_handler_mixing_heap_ops_with_scalar_superblocks() {
    // Interleaves pure scalar runs with heap reads so deferral, publish_roots
    // elision for read-only heap ops, and superblock boundaries interact.
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Mixed",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                int(Operation::Binary(Operator::Multiply, 2, 1)),
                instruction(ValueType::ListRef, Operation::EmptyInts),
                instruction(ValueType::ListRef, Operation::PrependInt(3, 4)),
                int(Operation::HeadInt(5)),
                int(Operation::Binary(Operator::Add, 6, 0)),
                instruction(ValueType::Bool, Operation::IsEmptyInts(5)),
                instruction(ValueType::Unit, Operation::If(8)),
                int(Operation::Binary(Operator::Add, 7, 1)),
                instruction(ValueType::Unit, Operation::Else(vec![10])),
                int(Operation::Binary(Operator::Subtract, 7, 1)),
                int(Operation::EndIf(vec![12])),
            ],
            state: 13,
            reply: 13,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn dead_heap_branch_pruning_unlocks_direct_scalar_entry_and_tail_self_recursion_compiles() {
    let directory = Directory::new();
    let mut program = program();
    program.functions = vec![
        Procedure {
            name: "sum_acc".into(),
            parameters: vec![("n".into(), ValueType::Int), ("acc".into(), ValueType::Int)],
            result: ValueType::Int,
            function: Function {
                instructions: vec![
                    instruction(ValueType::Unit, Operation::Constant(0)),
                    int(Operation::Argument(0)),
                    int(Operation::Argument(1)),
                    int(Operation::Constant(0)),
                    instruction(
                        ValueType::Bool,
                        Operation::Compare(Comparison::LessEqual, 1, 3),
                    ),
                    instruction(ValueType::Unit, Operation::If(4)),
                    instruction(ValueType::Unit, Operation::Else(vec![2, 1])),
                    int(Operation::Constant(1)),
                    int(Operation::Binary(Operator::Subtract, 1, 7)),
                    int(Operation::Binary(Operator::Add, 2, 1)),
                    int(Operation::Call {
                        function: 0,
                        arguments: vec![8, 9],
                    }),
                    int(Operation::EndIf(vec![10, 8])),
                    int(Operation::PhiValue(1)),
                ],
                state: 0,
                reply: 11,
            },
            source_line: None,
        },
        Procedure {
            name: "spin_both_arms".into(),
            parameters: vec![("n".into(), ValueType::Int)],
            result: ValueType::Int,
            function: Function {
                instructions: vec![
                    instruction(ValueType::Unit, Operation::Constant(0)),
                    int(Operation::Argument(0)),
                    int(Operation::Constant(0)),
                    instruction(ValueType::Bool, Operation::Compare(Comparison::Equal, 1, 2)),
                    instruction(ValueType::Unit, Operation::If(3)),
                    int(Operation::Call {
                        function: 1,
                        arguments: vec![1],
                    }),
                    instruction(ValueType::Unit, Operation::Else(vec![5])),
                    int(Operation::Call {
                        function: 1,
                        arguments: vec![2],
                    }),
                    int(Operation::EndIf(vec![7])),
                ],
                state: 0,
                reply: 8,
            },
            source_line: None,
        },
    ];
    program.handlers.push(handler(
        "PrunedDirect",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::NotEqual, 2, 2),
                ),
                instruction(ValueType::Unit, Operation::If(3)),
                instruction(ValueType::ListRef, Operation::EmptyInts),
                instruction(ValueType::Unit, Operation::Collect),
                int(Operation::Constant(0)),
                instruction(ValueType::Unit, Operation::Else(vec![7])),
                int(Operation::Binary(Operator::Add, 0, 1)),
                int(Operation::EndIf(vec![9])),
            ],
            state: 10,
            reply: 10,
        },
    ));
    program.handlers.push(handler(
        "TailSum",
        vec![("n", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Call {
                    function: 0,
                    arguments: vec![1, 0],
                }),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(library_contains(&directory, &direct_handler_symbol(0)));
}
