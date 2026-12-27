use super::*;

// ---------------------------------------------------------------- control flow

#[test]
fn if_without_else_merges_a_unit_else_arm() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) {
                if flag {
                    n = 1
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 1);
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    // A statement-level if produces a unit value.
    assert_eq!(function.instructions[end_pos].ty, ValueType::Unit);
}

#[test]
fn if_else_expression_lowers_to_branch_region_merging_both_values() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                if flag { 11 } else { 22 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    assert_eq!(function.instructions[end_pos].ty, ValueType::Int);
    assert_eq!(function.reply, end_pos);
    assert!(
        function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(11)))
    );
    assert!(
        function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(22)))
    );
}

#[test]
fn else_if_chains_lower_to_nested_branch_regions() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: bool, b: bool) -> int {
                if a { 1 } else if b { 2 } else { 3 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::Else(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 2);
}

#[test]
fn mutations_inside_branches_produce_phi_values_after_endif() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                var x = 0
                if flag {
                    x = 1
                } else {
                    x = 2
                }
                x
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let end_pos = positions(function, |op| matches!(op, Operation::EndIf(_)))[0];
    // One phi for the merged if value plus one for the mutated `x`.
    let phis = positions(function, |op| matches!(op, Operation::PhiValue(_)));
    assert_eq!(phis.len(), 1);
    assert!(phis[0] > end_pos);
}

#[test]
fn variables_not_mutated_in_branches_do_not_produce_extra_phis() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                let x = 5
                if flag { x } else { x }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::PhiValue(_))),
        0
    );
}

#[test]
fn while_loop_lowers_to_loop_while_endloop_region() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                while n < limit {
                    n = n + 1
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let loop_pos = positions(function, |op| matches!(op, Operation::Loop(_)));
    let while_pos = positions(function, |op| matches!(op, Operation::While(_, _)));
    let end_pos = positions(function, |op| matches!(op, Operation::EndLoop(_)));
    assert_eq!(loop_pos.len(), 1);
    assert_eq!(while_pos.len(), 1);
    assert_eq!(end_pos.len(), 1);
    assert!(loop_pos[0] < while_pos[0] && while_pos[0] < end_pos[0]);
    // The carried `n` state makes the loop header typed `int`.
    assert_eq!(function.instructions[loop_pos[0]].ty, ValueType::Int);
}

#[test]
fn while_loop_without_mutations_lowers_with_unit_loop_header() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                let x = 0
                while x < limit {
                    gc()
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let loop_pos = positions(function, |op| matches!(op, Operation::Loop(_)))[0];
    assert_eq!(function.instructions[loop_pos].ty, ValueType::Unit);
    assert_eq!(
        count(function, |op| matches!(op, Operation::PhiValue(_))),
        0
    );
}

#[test]
fn exclusive_for_range_loop_compares_less_than() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                for i in 0..limit {
                    n += i
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Loop(_))), 1);
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Less, _, _)
        )),
        1
    );
    // Exclusive ranges have no completion-flag compare.
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Greater, _, _)
        )),
        0
    );
    // Loop counter increment is a +1 add.
    assert!(function.instructions.iter().any(|instruction| matches!(
        &instruction.operation,
        Operation::Binary(Operator::Add, _, right) if matches!(op_at(function, *right), Operation::Constant(1))
    )));
}

#[test]
fn inclusive_for_range_loop_tracks_completion_flag() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                for i in 1..=limit {
                    n += i
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    // Inclusive loops seed the done flag with a start > end compare.
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Greater, _, _)
        )),
        1
    );
    // The body-end equality check `cur == end` drives the done flag branch.
    let equality = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert!(!equality.is_empty());
    // A nested branch region decides between stepping and finishing.
    assert!(count(function, |op| matches!(op, Operation::If(_))) >= 1);
}

#[test]
fn inclusive_range_with_empty_start_still_validates() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t {
                for i in 5..=1 {
                    n += i
                }
            }
        }
        "#,
    );
    program.validate().unwrap();
}

#[test]
fn scalar_list_loop_advances_a_cursor_without_materializing_tails() {
    use wings_ir::ScalarListCursor::{HasNext, Item, NextIndex, NextList};
    let program = lower_ok(
        "actor P {
            state n = 0
            on t(xs: [int]) { for item in xs { n += item } }
        }",
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Loop(_))), 1);
    for part in [HasNext, Item, NextList, NextIndex] {
        let cursors = count(
            function,
            |op| matches!(op, Operation::ListCursor(kind, ..) if *kind == part),
        );
        assert_eq!(cursors, 1);
    }
    assert_eq!(
        count(function, |op| matches!(op, Operation::TailInts(_))),
        0
    );
}

#[test]
fn nested_loops_produce_nested_loop_regions() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) {
                for i in 0..limit {
                    for j in 0..limit {
                        n += i * j
                    }
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Loop(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndLoop(_))), 2);
    let loops = positions(function, |op| matches!(op, Operation::Loop(_)));
    assert!(loops[0] < loops[1]);
}

#[test]
fn nested_control_flow_mixing_loops_and_branches_validates() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(limit: int) -> int {
                for i in 1..=limit {
                    if i % 2 == 0 {
                        n += i
                    } else {
                        while n < i {
                            n = n + 1
                        }
                    }
                }
                n
            }
        }
        "#,
    );
    program.validate().unwrap();
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::Loop(_))) >= 2);
    assert!(count(function, |op| matches!(op, Operation::If(_))) >= 1);
}

// ---------------------------------------------------------------- match

#[test]
fn match_on_integer_literals_lowers_to_equality_chain() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int) -> int {
                match v {
                    1 => 10,
                    2 => 20,
                    _ => 30,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert_eq!(compares.len(), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 2);
    assert_eq!(count(function, |op| matches!(op, Operation::EndIf(_))), 2);
}

#[test]
fn single_wildcard_match_arm_lowers_without_any_branch() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(v: int) -> int {
                match v {
                    _ => 7,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::If(_))), 0);
    assert!(
        function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(7)))
    );
}

#[test]
fn list_match_lowers_emptiness_test_and_head_tail_bindings() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(xs: [int]) -> int {
                match xs {
                    [] => 0,
                    [head, second, .._] => head + second,
                    [head] => head,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::IsEmptyInts(_))) >= 1);
    assert!(count(function, |op| matches!(op, Operation::HeadInt(_))) >= 2);
    assert!(count(function, |op| matches!(op, Operation::TailInts(_))) >= 1);
}

#[test]
fn null_match_on_nullable_pid_compares_against_null_pid() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int {
                let p: pid? = null
                match p {
                    null => 1,
                    _ => 2,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::NullPid)) >= 2);
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
}

#[test]
fn string_literal_match_uses_string_equality() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(s: str) -> int {
                match s {
                    "yes" => 1,
                    _ => 0,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::EqualStrings(..))),
        1
    );
}

#[test]
fn boolean_literal_match_compares_against_boolean_constant() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(flag: bool) -> int {
                match flag {
                    true => 1,
                    false => 0,
                }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, _, _))
    });
    assert_eq!(compares.len(), 1);
    let Operation::Compare(_, _, right) = op_at(function, compares[0]) else {
        unreachable!()
    };
    assert!(
        matches!(op_at(function, *right), Operation::Constant(1))
            && function.instructions[*right].ty == ValueType::Bool
    );
}
