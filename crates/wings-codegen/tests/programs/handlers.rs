use super::*;

#[test]
fn builds_loop_countdown_handler_without_direct_entry() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Countdown",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(10)),
                int(Operation::Loop(vec![1, 0])),
                int(Operation::PhiValue(1)),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Subtract, 2, 4)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 2, 6),
                ),
                instruction(ValueType::Unit, Operation::While(7, vec![2, 3])),
                int(Operation::EndLoop(vec![5, 3])),
                int(Operation::PhiValue(1)),
            ],
            state: 0,
            reply: 9,
        },
    ));
    program.validate().unwrap();
    let manifest = build_and_read(&program, &directory);
    assert_eq!(manifest.handlers.len(), 1);
    // Loops are not eligible for the direct scalar DAG entry.
    assert!(!library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_nested_loop_handler() {
    // outer = 3 iterations, inner = 2 iterations each; pure scalar arithmetic.
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Nested",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(3)),
                int(Operation::Loop(vec![1, 0])),
                int(Operation::PhiValue(1)),
                int(Operation::Constant(2)),
                int(Operation::Loop(vec![4, 3])),
                int(Operation::PhiValue(1)),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Add, 6, 7)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 5, 9),
                ),
                instruction(ValueType::Unit, Operation::While(10, vec![5, 6])),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Subtract, 5, 12)),
                int(Operation::EndLoop(vec![13, 8])),
                int(Operation::PhiValue(1)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 2, 16),
                ),
                instruction(ValueType::Unit, Operation::While(17, vec![2, 3])),
                int(Operation::Constant(1)),
                int(Operation::Binary(Operator::Subtract, 2, 19)),
                int(Operation::EndLoop(vec![20, 3])),
                int(Operation::PhiValue(1)),
            ],
            state: 0,
            reply: 21,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_multi_value_branch_merge_with_phi_results() {
    // if arg0 > 0 { (state + arg0, 100) } else { (state - arg0, 200) }
    // reply = first + second, exercising multi-value EndIf phis.
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Branch",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 1, 2),
                ),
                instruction(ValueType::Unit, Operation::If(3)),
                int(Operation::Binary(Operator::Add, 0, 1)),
                int(Operation::Constant(100)),
                instruction(ValueType::Unit, Operation::Else(vec![5, 6])),
                int(Operation::Binary(Operator::Subtract, 0, 1)),
                int(Operation::Constant(200)),
                int(Operation::EndIf(vec![8, 9])),
                int(Operation::PhiValue(1)),
                int(Operation::Binary(Operator::Add, 10, 11)),
            ],
            state: 0,
            reply: 12,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    // Multi-value merges are still a pure scalar DAG: direct entry emitted.
    assert!(library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_nested_if_inside_if() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "NestedIf",
        vec![("value", ValueType::Int)],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Argument(0)),
                int(Operation::Constant(0)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 1, 2),
                ),
                instruction(ValueType::Unit, Operation::If(3)),
                int(Operation::Constant(10)),
                instruction(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Greater, 1, 5),
                ),
                instruction(ValueType::Unit, Operation::If(6)),
                int(Operation::Constant(1)),
                instruction(ValueType::Unit, Operation::Else(vec![8])),
                int(Operation::Constant(2)),
                int(Operation::EndIf(vec![10])),
                instruction(ValueType::Unit, Operation::Else(vec![11])),
                int(Operation::Constant(3)),
                int(Operation::EndIf(vec![13])),
            ],
            state: 0,
            reply: 14,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_string_literal_and_length_handler_without_direct_entry() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Greet",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(
                    ValueType::StringRef,
                    Operation::StringLiteral("hello".into()),
                ),
                int(Operation::StringLen(1)),
                int(Operation::Binary(Operator::Add, 0, 2)),
            ],
            state: 3,
            reply: 3,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    // Heap-touching handlers never receive a direct scalar entry.
    assert!(!library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_bytes_literal_and_byte_manipulation_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Bytes",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                int(Operation::Constant(16)),
                int(Operation::Constant(65)),
                instruction(ValueType::BytesRef, Operation::FillBytes(1, 2)),
                int(Operation::Constant(0)),
                int(Operation::ByteAt(3, 4)),
                int(Operation::BytesLen(3)),
                int(Operation::Binary(Operator::Add, 5, 6)),
                instruction(ValueType::BytesRef, Operation::ReplaceByte([3, 4, 2])),
                int(Operation::Constant(0)),
                int(Operation::ReadI64Be(8, 9)),
                instruction(ValueType::BytesRef, Operation::ReplaceI64Be([8, 9, 7])),
                int(Operation::Binary(Operator::Add, 7, 10)),
                instruction(ValueType::BytesRef, Operation::BytesLiteral(vec![1, 2, 3])),
                int(Operation::BytesLen(13)),
                int(Operation::Binary(Operator::Add, 12, 14)),
            ],
            state: 15,
            reply: 15,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
    assert!(!library_contains(&directory, &direct_handler_symbol(0, 0)));
}

#[test]
fn builds_string_conversion_and_concatenation_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Strings",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::StringRef, Operation::IntToString(0)),
                instruction(ValueType::Bool, Operation::Constant(1)),
                instruction(ValueType::StringRef, Operation::BoolToString(2)),
                instruction(ValueType::StringRef, Operation::ConcatStrings(1, 3)),
                int(Operation::StringLen(4)),
                instruction(ValueType::BytesRef, Operation::StringBytes(4)),
                int(Operation::BytesLen(6)),
                instruction(ValueType::StringRef, Operation::StringFromBytes(6)),
                int(Operation::Constant(0)),
                int(Operation::StringAt(8, 9)),
                int(Operation::Binary(Operator::Add, 5, 7)),
            ],
            state: 11,
            reply: 11,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_string_slice_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.handlers.push(handler(
        "Slice",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(
                    ValueType::StringRef,
                    Operation::StringLiteral("abcdef".into()),
                ),
                int(Operation::Constant(1)),
                int(Operation::Constant(3)),
                instruction(ValueType::StringRef, Operation::StringSlice([1, 2, 3])),
                int(Operation::StringLen(4)),
            ],
            state: 5,
            reply: 5,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_list_operations_handler() {
    let directory = Directory::new();
    let mut program = program();
    program.schemas.lists = vec![ValueType::Int];
    program.handlers.push(handler(
        "Lists",
        vec![],
        Some(ValueType::Int),
        Function {
            instructions: vec![
                instruction(ValueType::Int, Operation::State),
                instruction(ValueType::ListRef(0), Operation::EmptyInts),
                int(Operation::Constant(7)),
                instruction(ValueType::ListRef(0), Operation::PrependInt(2, 1)),
                int(Operation::Constant(8)),
                instruction(ValueType::ListRef(0), Operation::PrependInt(4, 3)),
                int(Operation::HeadInt(5)),
                instruction(ValueType::ListRef(0), Operation::TailInts(5)),
                instruction(ValueType::Bool, Operation::IsEmptyInts(7)),
                int(Operation::HeadInt(7)),
                int(Operation::Binary(Operator::Add, 6, 9)),
            ],
            state: 10,
            reply: 10,
        },
    ));
    program.validate().unwrap();
    build_and_read(&program, &directory);
}

#[test]
fn builds_record_roundtrip_handler_and_preserves_schemas_in_manifest() {
    let directory = Directory::new();
    let mut program = program();
    program.schemas.records = vec![pair_record()];
    program.handlers.push(handler(
        "Records",
        vec![("delta", ValueType::Int)],
        Some(ValueType::Int),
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
                int(Operation::RecordField { value: 2, field: 0 }),
                int(Operation::RecordField { value: 2, field: 1 }),
                int(Operation::Binary(Operator::Add, 3, 4)),
            ],
            state: 5,
            reply: 5,
        },
    ));
    program.validate().unwrap();
    let manifest = build_and_read(&program, &directory);
    assert_eq!(manifest.schemas.records.len(), 1);
    assert_eq!(manifest.schemas.records[0].name, "Pair");
    assert_eq!(manifest.schemas.records[0].fields.len(), 2);
}

#[test]
fn builds_handler_replying_with_escaping_record() {
    let directory = Directory::new();
    let mut program = program();
    program.schemas.records = vec![pair_record()];
    program.handlers.push(handler(
        "MakePair",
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
    let manifest = build_and_read(&program, &directory);
    assert_eq!(manifest.handlers[0].reply, Some(ValueType::RecordRef(0)));
}
