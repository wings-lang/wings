use super::*;

#[test]
fn string_equality_validates_both_types_and_keeps_last_use_operands_rooted() {
    let mut program = valid_program();
    program.handlers[0].reply = Some(ValueType::Bool);
    let s = || instruction(ValueType::StringRef, Operation::StringLiteral("中".into()));
    program.handlers[0].function = Function {
        instructions: vec![
            instruction(ValueType::Int, Operation::State),
            s(),
            s(),
            instruction(ValueType::Bool, Operation::EqualStrings(1, 2)),
        ],
        state: 0,
        reply: 3,
    };
    program.validate().unwrap();
    let roots = program.handlers[0].function.root_plan();
    assert_eq!(roots.at[3], vec![1, 2]);
    for (ty, operation) in [
        (ValueType::Int, Operation::EqualStrings(1, 2)),
        (ValueType::Bool, Operation::EqualStrings(0, 2)),
        (ValueType::Bool, Operation::EqualStrings(1, 0)),
        (ValueType::Bool, Operation::EqualStrings(1, 3)),
        (ValueType::Bool, Operation::Compare(Comparison::Equal, 1, 2)),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[3] = instruction(ty, operation);
        assert!(invalid.validate().is_err());
    }
}

#[test]
fn string_index_and_slice_validate_scalar_operands_and_root_the_source() {
    let mut program = valid_program();
    let function = &mut program.handlers[0].function;
    function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(
            ValueType::StringRef,
            Operation::StringLiteral("Aé😀".into()),
        ),
        instruction(ValueType::Int, Operation::Constant(1)),
        instruction(ValueType::Int, Operation::StringAt(1, 2)),
        instruction(ValueType::Int, Operation::Constant(1)),
        instruction(ValueType::StringRef, Operation::StringSlice([1, 2, 4])),
        instruction(ValueType::Int, Operation::StringLen(5)),
    ];
    function.state = 0;
    function.reply = 6;
    program.validate().unwrap();
    let roots = program.handlers[0].function.root_plan();
    assert!(roots.at[3].contains(&1));
    assert!(roots.at[5].contains(&1));
    assert!(roots.at[6].contains(&5));
    for (index, ty, operation) in [
        (3, ValueType::StringRef, Operation::StringAt(1, 2)),
        (3, ValueType::Int, Operation::StringAt(0, 2)),
        (3, ValueType::Int, Operation::StringAt(1, 1)),
        (5, ValueType::Int, Operation::StringSlice([1, 2, 4])),
        (5, ValueType::StringRef, Operation::StringSlice([0, 2, 4])),
        (5, ValueType::StringRef, Operation::StringSlice([1, 1, 4])),
        (5, ValueType::StringRef, Operation::StringSlice([1, 2, 1])),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[index] = instruction(ty, operation);
        assert!(invalid.validate().is_err());
    }
}

#[test]
fn named_record_ir_rejects_forged_schema_field_types_and_external_signatures() {
    let mut program = valid_program();
    program.schemas.records = vec![
        wings_abi::RecordSchema {
            name: "A".into(),
            fields: vec![("text".into(), ValueType::StringRef)],
        },
        wings_abi::RecordSchema {
            name: "B".into(),
            fields: vec![("text".into(), ValueType::StringRef)],
        },
    ];
    program.handlers[0].function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(
            ValueType::StringRef,
            Operation::StringLiteral("中😀".into()),
        ),
        instruction(
            ValueType::RecordRef(0),
            Operation::RecordNew {
                schema: 0,
                arguments: vec![1],
            },
        ),
        instruction(
            ValueType::StringRef,
            Operation::RecordField { value: 2, field: 0 },
        ),
        instruction(ValueType::Int, Operation::StringLen(3)),
    ];
    program.handlers[0].function.state = 0;
    program.handlers[0].function.reply = 4;
    program.validate().unwrap();
    let roots = program.handlers[0].function.root_plan();
    assert!(roots.at[2].contains(&1));
    assert!(roots.at[3].contains(&2));
    for (index, ty, operation) in [
        (
            2,
            ValueType::RecordRef(1),
            Operation::RecordNew {
                schema: 0,
                arguments: vec![1],
            },
        ),
        (
            2,
            ValueType::RecordRef(0),
            Operation::RecordNew {
                schema: 0,
                arguments: vec![0],
            },
        ),
        (
            2,
            ValueType::RecordRef(0),
            Operation::RecordNew {
                schema: 0,
                arguments: vec![],
            },
        ),
        (
            2,
            ValueType::RecordRef(0),
            Operation::RecordNew {
                schema: 99,
                arguments: vec![1],
            },
        ),
        (
            2,
            ValueType::RecordRef(0),
            Operation::RecordNew {
                schema: 0,
                arguments: vec![99],
            },
        ),
        (
            3,
            ValueType::Int,
            Operation::RecordField { value: 2, field: 0 },
        ),
        (
            3,
            ValueType::StringRef,
            Operation::RecordField { value: 1, field: 0 },
        ),
        (
            3,
            ValueType::StringRef,
            Operation::RecordField { value: 2, field: 1 },
        ),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[index] = instruction(ty, operation);
        assert!(invalid.validate().is_err());
    }
    let mut invalid = program.clone();
    invalid.handlers[0].parameters[0].1 = ValueType::RecordRef(0);
    assert!(invalid.validate().is_err());
    let mut invalid = program.clone();
    invalid.state = ValueType::RecordRef(u16::MAX);
    assert!(invalid.validate().is_err());
    let mut invalid = program;
    invalid.handlers[0].reply = Some(ValueType::RecordRef(0));
    assert!(invalid.validate().is_err());
}

#[test]
fn string_literals_validate_type_individual_and_aggregate_data_limits() {
    let mut program = valid_program();
    program.handlers[0].function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(
            ValueType::StringRef,
            Operation::StringLiteral("a".repeat(65536)),
        ),
        instruction(ValueType::Int, Operation::StringLen(1)),
    ];
    program.handlers[0].function.state = 0;
    program.handlers[0].function.reply = 2;
    program.validate().unwrap();
    for (ty, value) in [(ValueType::Int, "a"), (ValueType::BytesRef, "a")] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[1] =
            instruction(ty, Operation::StringLiteral(value.into()));
        assert!(invalid.validate().is_err());
    }
    let mut invalid = program.clone();
    invalid.handlers[0].function.instructions[1].operation =
        Operation::StringLiteral("a".repeat(65537));
    assert!(invalid.validate().is_err());
    let mut total = program.clone();
    total.handlers[0]
        .function
        .instructions
        .extend((0..15).map(|_| {
            instruction(
                ValueType::StringRef,
                Operation::StringLiteral("a".repeat(65536)),
            )
        }));
    total.validate().unwrap();
    total.handlers[0].function.instructions.push(instruction(
        ValueType::StringRef,
        Operation::StringLiteral("a".into()),
    ));
    assert!(
        total
            .validate()
            .unwrap_err()
            .contains("1 MiB total string literal")
    );
}

#[test]
fn string_ir_preserves_typed_roots_and_rejects_forged_operands_and_boundaries() {
    let mut program = valid_program();
    program.handlers[0].function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(4)),
        instruction(ValueType::Int, Operation::Constant(97)),
        instruction(ValueType::BytesRef, Operation::FillBytes(1, 2)),
        instruction(ValueType::StringRef, Operation::StringFromBytes(3)),
        instruction(ValueType::StringRef, Operation::ConcatStrings(4, 4)),
        instruction(ValueType::BytesRef, Operation::StringBytes(5)),
        instruction(ValueType::Int, Operation::StringLen(5)),
    ];
    program.handlers[0].function.state = 0;
    program.handlers[0].function.reply = 7;
    program.validate().unwrap();
    let roots = program.handlers[0].function.root_plan();
    assert!(roots.at[4].contains(&3));
    assert!(roots.at[5].contains(&4));
    assert!(roots.at[6].contains(&5));
    assert!(roots.at[7].contains(&5));
    for (index, operation) in [
        (4, Operation::StringFromBytes(0)),
        (4, Operation::StringFromBytes(4)),
        (5, Operation::ConcatStrings(3, 4)),
        (5, Operation::ConcatStrings(4, 3)),
        (6, Operation::StringBytes(3)),
        (7, Operation::StringLen(3)),
    ] {
        let mut invalid = program.clone();
        invalid.handlers[0].function.instructions[index].operation = operation;
        assert!(invalid.validate().is_err());
    }
    let mut messages = program.clone();
    messages.handlers[0].parameters[0].1 = ValueType::StringRef;
    messages.validate().unwrap();
    let mut invalid = program.clone();
    invalid.handlers[0].reply = Some(ValueType::StringRef);
    invalid.handlers[0].function.reply = 5;
    invalid.validate().unwrap();
    invalid.handlers[0].reply = Some(ValueType::BytesRef);
    assert!(invalid.validate().is_err());
}

#[test]
fn byte_i64_operations_validate_types_and_preserve_last_use_source_roots() {
    let mut program = valid_program();
    program.handlers[0].function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(16)),
        instruction(ValueType::Int, Operation::Constant(0)),
        instruction(ValueType::BytesRef, Operation::FillBytes(1, 2)),
        instruction(ValueType::BytesRef, Operation::ReplaceI64Be([3, 2, 1])),
        instruction(ValueType::Int, Operation::ReadI64Be(4, 2)),
    ];
    program.handlers[0].function.state = 0;
    program.handlers[0].function.reply = 5;
    program.validate().unwrap();
    let roots = program.handlers[0].function.root_plan();
    assert!(roots.at[4].contains(&3));
    assert!(roots.at[5].contains(&4));
    for operation in [
        Operation::ReplaceI64Be([3, 3, 1]),
        Operation::ReplaceI64Be([3, 1, 9]),
        Operation::ReadI64Be(2, 1),
    ] {
        let mut bad = program.clone();
        bad.handlers[0].function.instructions[4].operation = operation;
        assert!(bad.validate().is_err());
    }
}

#[test]
fn bytes_operations_validate_types_operands_roots_and_external_boundaries() {
    let mut program = valid_program();
    program.handlers[0].function.instructions = vec![
        instruction(ValueType::Int, Operation::State),
        instruction(ValueType::Int, Operation::Constant(4)),
        instruction(ValueType::Int, Operation::Constant(0)),
        instruction(ValueType::BytesRef, Operation::FillBytes(1, 2)),
        instruction(ValueType::BytesRef, Operation::ReplaceByte([3, 2, 1])),
        instruction(ValueType::Int, Operation::ByteAt(4, 2)),
        instruction(ValueType::Int, Operation::BytesLen(3)),
    ];
    program.handlers[0].function.state = 0;
    program.handlers[0].function.reply = 5;
    program.validate().unwrap();
    let roots = program.handlers[0].function.root_plan();
    assert!(roots.at[4].contains(&3));
    assert!(roots.at[5].contains(&3) && roots.at[5].contains(&4));
    for operation in [
        Operation::FillBytes(3, 2),
        Operation::ReplaceByte([3, 3, 1]),
        Operation::ReplaceByte([3, 1, 9]),
    ] {
        let mut bad = program.clone();
        bad.handlers[0].function.instructions[4].operation = operation;
        assert!(bad.validate().is_err());
    }
    program.handlers[0].parameters[0].1 = ValueType::BytesRef;
    program.validate().unwrap();
    program.handlers[0].reply = Some(ValueType::BytesRef);
    assert!(program.validate().is_err());
    program.handlers[0].function.reply = 3;
    program.validate().unwrap();
}
