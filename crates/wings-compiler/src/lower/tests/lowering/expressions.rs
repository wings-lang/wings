use super::*;

// ---------------------------------------------------------------- literals

#[test]
fn integer_boolean_and_unit_literals_lower_to_typed_constants() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on ints -> int { 42 }
            on bools -> bool { true }
            on neg -> bool { false }
        }
        "#,
    );
    let ints = &handler(&program, "ints").function;
    assert!(ints.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(42)
    ) && instruction.ty == ValueType::Int));
    let bools = &handler(&program, "bools").function;
    assert!(bools.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(1)
    ) && instruction.ty == ValueType::Bool));
    let neg = &handler(&program, "neg").function;
    assert!(neg.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(0)
    ) && instruction.ty == ValueType::Bool));
}

#[test]
fn negative_integer_literals_fold_to_signed_constants() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { -7 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(function.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(-7)
    ) && instruction.ty == ValueType::Int));
    assert_eq!(count(function, |op| matches!(op, Operation::Negate(_))), 0);
}

#[test]
fn unary_minus_on_a_variable_lowers_to_negate_operation() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int) -> int { -v }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let negate = positions(function, |op| matches!(op, Operation::Negate(_)));
    assert_eq!(negate.len(), 1);
    let operand = match op_at(function, negate[0]) {
        Operation::Negate(register) => *register,
        _ => unreachable!(),
    };
    assert!(matches!(op_at(function, operand), Operation::Argument(_)));
}

#[test]
fn string_and_bytes_literals_lower_to_literal_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int {
                let s = "hello"
                let b = b"\x00\xffok"
                s.len() + b.len()
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::StringLiteral(value) if value == "hello"
    ) && instruction.ty
        == ValueType::StringRef));
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::BytesLiteral(bytes) if bytes == &[0x00, 0xff, b'o', b'k']
    ) && instruction.ty
        == ValueType::BytesRef));
}

// ---------------------------------------------------------------- operators

#[test]
fn arithmetic_operators_lower_to_matching_binary_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on add(a: int, b: int) -> int { a + b }
            on sub(a: int, b: int) -> int { a - b }
            on mul(a: int, b: int) -> int { a * b }
            on div(a: int, b: int) -> int { a / b }
            on rem(a: int, b: int) -> int { a % b }
        }
        "#,
    );
    for (name, operator) in [
        ("add", Operator::Add),
        ("sub", Operator::Subtract),
        ("mul", Operator::Multiply),
        ("div", Operator::Divide),
        ("rem", Operator::Remainder),
    ] {
        let function = &handler(&program, name).function;
        let found: Vec<Operator> = function
            .instructions
            .iter()
            .filter_map(|instruction| match instruction.operation {
                Operation::Binary(op, _, _) if instruction.ty == ValueType::Int => Some(op),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&found[..], [single] if matches!(single, x if std::mem::discriminant(x) == std::mem::discriminant(&operator))),
            "{name}: expected exactly one matching binary op, found {found:?}"
        );
    }
}

#[test]
fn comparison_operators_lower_to_matching_compare_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on eq(a: int, b: int) -> bool { a == b }
            on ne(a: int, b: int) -> bool { a != b }
            on lt(a: int, b: int) -> bool { a < b }
            on le(a: int, b: int) -> bool { a <= b }
            on gt(a: int, b: int) -> bool { a > b }
            on ge(a: int, b: int) -> bool { a >= b }
        }
        "#,
    );
    for (name, comparison) in [
        ("eq", Comparison::Equal),
        ("ne", Comparison::NotEqual),
        ("lt", Comparison::Less),
        ("le", Comparison::LessEqual),
        ("gt", Comparison::Greater),
        ("ge", Comparison::GreaterEqual),
    ] {
        let function = &handler(&program, name).function;
        let found: Vec<Comparison> = function
            .instructions
            .iter()
            .filter_map(|instruction| match instruction.operation {
                Operation::Compare(op, _, _) => Some(op),
                _ => None,
            })
            .collect();
        assert!(
            matches!(&found[..], [single] if std::mem::discriminant(single) == std::mem::discriminant(&comparison)),
            "{name}: expected exactly one compare op, found {found:?}"
        );
        let bool_results = function
            .instructions
            .iter()
            .filter(|instruction| matches!(instruction.operation, Operation::Compare(..)))
            .all(|instruction| instruction.ty == ValueType::Bool);
        assert!(bool_results, "{name}: compare results must be bool");
    }
}

#[test]
fn multiplication_binds_tighter_than_addition() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { 2 + 3 * 4 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let mul = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Multiply, _, _))
    });
    let add = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Add, _, _))
    });
    assert_eq!(mul.len(), 1);
    assert_eq!(add.len(), 1);
    let (Operation::Binary(_, mul_left, mul_right), Operation::Binary(_, add_left, add_right)) =
        (op_at(function, mul[0]), op_at(function, add[0]))
    else {
        unreachable!()
    };
    // The multiply consumes the constants 3 and 4; the add consumes 2 and the multiply.
    assert!(matches!(op_at(function, *mul_left), Operation::Constant(3)));
    assert!(matches!(
        op_at(function, *mul_right),
        Operation::Constant(4)
    ));
    assert!(matches!(op_at(function, *add_left), Operation::Constant(2)));
    assert_eq!(*add_right, mul[0]);
}

#[test]
fn subtraction_and_division_are_left_associative() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { 8 - 3 - 2 }
            on d -> int { 16 / 4 / 2 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let subs = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Subtract, _, _))
    });
    assert_eq!(subs.len(), 2);
    // Left-associative: the second subtraction consumes the result of the first.
    let Operation::Binary(_, second_left, second_right) = op_at(function, subs[1]) else {
        unreachable!()
    };
    assert_eq!(*second_left, subs[0]);
    assert!(matches!(
        op_at(function, *second_right),
        Operation::Constant(2)
    ));

    let function = &handler(&program, "d").function;
    let divs = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Divide, _, _))
    });
    assert_eq!(divs.len(), 2);
    let Operation::Binary(_, second_left, _) = op_at(function, divs[1]) else {
        unreachable!()
    };
    assert_eq!(*second_left, divs[0]);
}

#[test]
fn parentheses_override_multiplication_precedence() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int { (2 + 3) * 4 }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let mul = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Multiply, _, _))
    });
    let add = positions(function, |op| {
        matches!(op, Operation::Binary(Operator::Add, _, _))
    });
    assert_eq!(mul.len(), 1);
    assert_eq!(add.len(), 1);
    let Operation::Binary(_, mul_left, mul_right) = op_at(function, mul[0]) else {
        unreachable!()
    };
    assert_eq!(*mul_left, add[0]);
    assert!(matches!(
        op_at(function, *mul_right),
        Operation::Constant(4)
    ));
}

#[test]
fn boolean_not_lowers_to_equality_with_false() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> bool { !flag }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert_eq!(compares.len(), 1);
    let Operation::Compare(_, left, right) = op_at(function, compares[0]) else {
        unreachable!()
    };
    assert!(matches!(op_at(function, *left), Operation::Argument(_)));
    assert!(
        matches!(op_at(function, *right), Operation::Constant(0))
            && function.instructions[*right].ty == ValueType::Bool
    );
}

#[test]
fn logical_and_short_circuits_through_a_branch_region() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool) -> bool { a && b }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 1);
    assert_eq!(count(function, |op| matches!(op, Operation::Else(_))), 1);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 1);
    // The else arm of `a && b` must produce constant false.
    let if_pos = positions(function, |op| matches!(op, Operation::If(_)))[0];
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    assert!(if_pos < end_pos);
    assert!(function.instructions[end_pos].ty == ValueType::Bool);
    assert!(function.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(0)
    ) && instruction.ty == ValueType::Bool));
}

#[test]
fn logical_or_short_circuits_through_a_branch_region_with_true_first_arm() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool) -> bool { a || b }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 1);
    assert!(function.instructions.iter().any(|instruction| matches!(
        instruction.operation,
        Operation::Constant(1)
    ) && instruction.ty == ValueType::Bool));
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    assert!(function.instructions[end_pos].ty == ValueType::Bool);
}

#[test]
fn chained_logical_operators_produce_nested_branch_regions() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool, c: bool) -> bool { a && b || c }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 2);
    assert_eq!(
        count(function, |op| matches!(op, Operation::While(_, _))),
        0
    );
}

#[test]
fn list_index_coalesce_skips_the_optional_record() {
    let program = lower_ok(
        r#"
        actor P {
            on pick(items: [int], index: int) -> int { items[index] ?? -1 }
        }
        "#,
    );
    assert!(
        !program
            .schemas
            .records
            .iter()
            .any(|record| record.name == "$Opt$int"),
        "{:?}",
        program.schemas.records
    );
    let function = &handler(&program, "pick").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::RecordNew { .. })),
        0
    );
    assert_eq!(
        count(function, |op| matches!(op, Operation::RecordField { .. })),
        0
    );
    assert!(count(function, |op| matches!(op, Operation::ListCursor(_, _, _))) > 0);
}

#[test]
fn list_index_coalesce_with_optional_fallback_builds_one_optional_record() {
    let program = lower_ok(
        r#"
        actor P {
            on maybe(items: [int], index: int, fallback: int?) -> int {
                (items[index] ?? fallback) ?? -5
            }
        }
        "#,
    );
    let schema = program
        .schemas
        .records
        .iter()
        .position(|record| record.name == "$Opt$int")
        .expect("$Opt$int schema");
    let schema = u16::try_from(schema).unwrap();
    let function = &handler(&program, "maybe").function;
    // One optional record reconstructs the optional parameter; the coalesce hit
    // arm builds one more, while the fallback arm reuses the parameter record.
    assert_eq!(
        count(
            function,
            |op| matches!(op, Operation::RecordNew { schema: found, .. } if *found == schema)
        ),
        2
    );
}

fn nested_list_index_coalesce(depth: usize) -> String {
    let mut expression = "-1".to_string();
    for index in (0..depth).rev() {
        expression = format!("(items[{index}] ?? {expression})");
    }
    format!("actor P {{ on nested(items: [int]) -> int => {expression} }}")
}

#[test]
fn nested_list_index_coalesce_stays_linear() {
    let seven = lower_ok(&nested_list_index_coalesce(7));
    let sixteen = lower_ok(&nested_list_index_coalesce(16));
    for program in [&seven, &sixteen] {
        assert!(
            !program
                .schemas
                .records
                .iter()
                .any(|record| record.name == "$Opt$int"),
            "{:?}",
            program.schemas.records
        );
    }
    for (depth, program) in [(7, &seven), (16, &sixteen)] {
        let function = &handler(program, "nested").function;
        assert_eq!(
            count(function, |op| matches!(op, Operation::Constant(-1))),
            1,
            "fallback lowered more than once at depth {depth}"
        );
    }
    let seven_ops = handler(&seven, "nested").function.instructions.len();
    let sixteen_ops = handler(&sixteen, "nested").function.instructions.len();
    assert!(sixteen_ops < wings_ir::MAX_OPERATIONS);
    let four_ops = handler(&lower_ok(&nested_list_index_coalesce(4)), "nested")
        .function
        .instructions
        .len();
    let eight_ops = handler(&lower_ok(&nested_list_index_coalesce(8)), "nested")
        .function
        .instructions
        .len();
    assert_eq!((eight_ops - four_ops) * 2, sixteen_ops - eight_ops);
    assert_eq!((seven_ops - four_ops) * 4, sixteen_ops - four_ops);
}

#[test]
fn list_index_if_let_and_let_else_avoid_optional_records() {
    let program = lower_ok(
        r#"
        actor P {
            on branch(items: [int], index: int) -> int {
                if let value = items[index] { value + 1 } else { -1 }
            }
            on guard_chain(items: [int], i: int, j: int) -> int {
                if let a = items[i] && let b = items[j] && a > b { a - b } else { 0 }
            }
            on early(items: [int], index: int) -> int {
                let value = items[index] else { return -1 }
                value * 2
            }
            on loop_let(items: [int]) -> int {
                var i = 0
                var sum = 0
                while let v = items[i] && v > 0 {
                    sum += v
                    i += 1
                }
                sum
            }
        }
        "#,
    );
    assert!(
        !program
            .schemas
            .records
            .iter()
            .any(|record| record.name == "$Opt$int"),
        "{:?}",
        program.schemas.records
    );
    for name in ["branch", "guard_chain", "early", "loop_let"] {
        let function = &handler(&program, name).function;
        assert_eq!(
            count(function, |op| matches!(op, Operation::RecordNew { .. })),
            0,
            "{name} built a temporary record"
        );
        assert_eq!(
            count(function, |op| matches!(op, Operation::RecordField { .. })),
            0,
            "{name} read a temporary record field"
        );
        assert!(
            count(function, |op| matches!(op, Operation::ListCursor(_, _, _))) > 0,
            "{name} should walk list directly"
        );
    }
}

#[test]
fn compound_assignments_lower_to_plain_binary_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: int) {
                n += a
                n -= 1
                n *= 2
                n /= 3
                n %= 4
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    for operator in [
        Operator::Add,
        Operator::Subtract,
        Operator::Multiply,
        Operator::Divide,
        Operator::Remainder,
    ] {
        assert!(
            positions(function, |op| matches!(op, Operation::Binary(found, _, _) if std::mem::discriminant(found) == std::mem::discriminant(&operator)))
                .len() == 1,
            "missing compound assignment operator {operator:?}"
        );
    }
}
