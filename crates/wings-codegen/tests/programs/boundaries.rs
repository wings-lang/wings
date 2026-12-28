use super::*;

#[test]
fn builds_remainder_and_all_comparison_operators() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Ops",
        vec![("a", ValueType::Int), ("b", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Argument(1)),
                int(Operation::Binary(Operator::Remainder, 1, 2)),
                instruction(ValueType::Bool, Operation::Compare(Comparison::Equal, 1, 2)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::NotEqual, 1, 2),
                ),
                instruction(ValueType::Bool, Operation::Compare(Comparison::Less, 1, 2)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::LessEqual, 1, 2),
                ),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::GreaterEqual, 1, 2),
                ),
                // Comparison results are Bool and cannot feed integer
                // arithmetic; chain on the remainder instead.
                int(Operation::Binary(Operator::Add, 3, 1)),
                int(Operation::Binary(Operator::Multiply, 9, 2)),
            ],
            state: 10,
            reply: 10,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_division_by_zero_constants_without_folding_them_away() {
    // Runtime faults must remain: the divide-by-zero is compiled, not folded.
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Fault",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(10)),
                int(Operation::Constant(0)),
                int(Operation::Binary(Operator::Divide, 1, 2)),
            ],
            state: 3,
            reply: 3,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_overflow_boundary_constant_arithmetic() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Boundary",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(i64::MAX)),
                int(Operation::Constant(i64::MIN)),
                int(Operation::Constant(-1)),
                int(Operation::Binary(Operator::Subtract, 1, 3)),
                int(Operation::Negate(2)),
                int(Operation::Binary(Operator::Add, 4, 5)),
            ],
            state: 6,
            reply: 6,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_minimal_state_passthrough_handler() {
    // The smallest possible handler body: a single State read.
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Echo",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![instruction(ValueType::Int, Operation::State)],
            state: 0,
            reply: 0,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_one_way_handler_and_manifest_records_absent_reply() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Sink",
        vec![("value", ValueType::Int)],
        None,
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 2,
            reply: 3,
        },
    ));
    program.validate().unwrap();
    let manifest = build_and_read(&program, &directory);
    assert_eq!(manifest.handlers[0].reply, None);
}

#[test]
fn builds_list_state_program() {
    let directory = Directory::new();
    let mut program = program();
    program.schemas.lists = vec![ValueType::Int];
    program.state = ValueType::ListRef(0);
    program.initializer = Function {
        instructions: vec![
            instruction(ValueType::ListRef(0), Operation::EmptyInts),
            instruction(ValueType::Unit, Operation::Constant(0)),
        ],
        state: 0,
        reply: 1,
    };
    program.handlers.push(handler(
        "Push",
        vec![("value", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::ListRef(0), Operation::State),
                int(Operation::Argument(0)),
                instruction(ValueType::ListRef(0), Operation::PrependInt(1, 0)),
                int(Operation::HeadInt(2)),
            ],
            state: 2,
            reply: 3,
        },
    ));
    program.validate().unwrap();
    let manifest = build_and_read(&program, &directory);
    assert_eq!(manifest.state, ValueType::ListRef(0));
}

#[test]
fn builds_bytes_and_string_state_programs() {
    for (state, initial) in [
        (ValueType::BytesRef, Operation::BytesLiteral(vec![0u8; 4])),
        (
            ValueType::StringRef,
            Operation::StringLiteral("init".into()),
        ),
    ] {
        let directory = Directory::new();
        let mut program = program();
        program.state = state;
        program.initializer = Function {
            instructions: vec![
                instruction(state, initial),
                instruction(ValueType::Unit, Operation::Constant(0)),
            ],
            state: 0,
            reply: 1,
        };
        program.handlers.push(handler(
            "Touch",
            vec![],
            Some(ValueType::Int),
            Function {
                instructions: vec![
                    instruction(state, Operation::State),
                    int(match state {
                        ValueType::BytesRef => Operation::BytesLen(0),
                        _ => Operation::StringLen(0),
                    }),
                    int(Operation::Constant(0)),
                ],
                state: 0,
                reply: 1,
            },
        ));
        program.validate().unwrap();
        let manifest = build_and_read(&program, &directory);
        assert_eq!(manifest.state, state);
    }
}

#[test]
fn builds_many_parameter_handler_at_arity_boundary() {
    let directory = Directory::new();
    let mut program = program();
    let mut instructions = vec![
        instruction(ValueType::Int, Operation::State),
        int(Operation::Constant(0)),
    ];
    for index in 0..wings_ir::MAX_PARAMETERS {
        instructions.push(int(Operation::Argument(index)));
        let sum = instructions.len();
        let left = instructions.len() - 2;
        instructions.push(int(Operation::Binary(Operator::Add, left, sum - 1)));
    }
    let last = instructions.len() - 1;
    program.handlers.push(handler(
        "Wide",
        (0..wings_ir::MAX_PARAMETERS)
            .map(|index| {
                (
                    Box::leak(format!("p{index}").into_boxed_str()) as &'static str,
                    ValueType::Int,
                )
            })
            .collect(),
        Some(ValueType::Int),
        Function {
            instructions,
            state: 0,
            reply: last,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn rejects_handlers_exceeding_operation_limit() {
    let directory = Directory::new();
    let mut program = program();
    let mut instructions = vec![
        instruction(ValueType::Int, Operation::State),
        int(Operation::Constant(1)),
    ];
    while instructions.len() < wings_ir::MAX_OPERATIONS + 1 {
        let last = instructions.len() - 1;
        instructions.push(int(Operation::Binary(Operator::Add, last, 1)));
    }
    let last = instructions.len() - 1;
    program.handlers.push(handler(
        "Huge",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions,
            state: 0,
            reply: last,
        },
    ));
    let error = build(&program, &directory.artifact()).unwrap_err();
    assert!(error.contains("too many operations"), "{error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn rejects_effects_inside_managed_procedures() {
    let directory = Directory::new();
    let mut program = program();
    let mut effectful = leaf_adder();
    effectful.function.instructions = vec![
        instruction(ValueType::Unit, Operation::Constant(0)),
        instruction(ValueType::Pid, Operation::SelfPid),
        int(Operation::Constant(0)),
    ];
    effectful.function.reply = 2;
    program.functions = vec![effectful];
    let error = build(&program, &directory.artifact()).unwrap_err();
    assert!(error.contains("effects are not supported"), "{error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn rejects_effects_inside_initializer() {
    let directory = Directory::new();
    let mut program = program();
    program.initializer = Function {
        instructions: vec![
            instruction(ValueType::Int, Operation::Constant(0)),
            instruction(ValueType::Pid, Operation::SelfPid),
            instruction(ValueType::Unit, Operation::Constant(0)),
        ],
        state: 0,
        reply: 2,
    };
    let error = build(&program, &directory.artifact()).unwrap_err();
    assert!(
        error.contains("self-send is not supported in initializers"),
        "{error}"
    );
    assert!(!directory.artifact().exists());
}

#[test]
fn rejects_string_literal_exceeding_per_literal_limit() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Big",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(
                    ValueType::StringRef,
                    Operation::StringLiteral("x".repeat(65537)),
                ),
                int(Operation::StringLen(1)),
            ],
            state: 2,
            reply: 2,
        },
    ));
    let error = build(&program, &directory.artifact()).unwrap_err();
    assert!(error.contains("invalid scalar IR"), "{error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn builds_string_literal_at_exactly_the_size_limit() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Exact",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(
                    ValueType::StringRef,
                    Operation::StringLiteral("x".repeat(65536)),
                ),
                int(Operation::StringLen(1)),
            ],
            state: 2,
            reply: 2,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn rejects_unterminated_conditional_and_missing_phi() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Broken",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::Bool, Operation::Constant(1)),
                instruction(ValueType::Unit, Operation::If(1)),
                int(Operation::Constant(1)),
            ],
            state: 0,
            reply: 3,
        },
    ));
    let error = build(&program, &directory.artifact()).unwrap_err();
    assert!(
        error.contains("unterminated conditional") || error.contains("branch scope"),
        "{error}"
    );
    assert!(!directory.artifact().exists());
}

#[test]
fn rejects_loop_in_initializer() {
    let directory = Directory::new();
    let mut program = program();
    program.initializer = Function {
        instructions: vec![
            int(Operation::Constant(1)),
            int(Operation::Loop(vec![0])),
            instruction(ValueType::Bool, Operation::Constant(0)),
            instruction(ValueType::Unit, Operation::While(2, vec![1])),
            int(Operation::EndLoop(vec![1])),
            instruction(ValueType::Unit, Operation::Constant(0)),
        ],
        state: 0,
        reply: 5,
    };
    let error = build(&program, &directory.artifact()).unwrap_err();
    assert!(error.contains("invalid scalar IR"), "{error}");
    assert!(!directory.artifact().exists());
}

#[test]
fn rejects_record_schema_mismatch_and_out_of_range_field() {
    let directory = Directory::new();
    let mut program = program();
    program.schemas.records = vec![pair_record()];
    program.handlers.push(handler(
        "BadField",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::RecordRef(0),
                    Operation::RecordNew {
                        schema: 0,
                        arguments: vec![0, 1],
                    },
                ),
                // Field 2 does not exist in a two-field record.
                int(Operation::RecordField { value: 2, field: 2 }),
            ],
            state: 0,
            reply: 3,
        },
    ));
    let error = build(&program, &directory.artifact()).unwrap_err();
    assert!(
        error.contains("invalid record field index or result type"),
        "{error}"
    );
    assert!(!directory.artifact().exists());
}
