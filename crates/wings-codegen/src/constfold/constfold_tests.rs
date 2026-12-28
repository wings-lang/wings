use wings_abi::ValueType;
use wings_ir::{Comparison, Function, Instruction, Operation, Operator};

use super::fold_constants;

#[test]
fn folds_safe_constants_and_preserves_overflow_and_div_by_zero_faults() {
    let mut function = Function {
        instructions: vec![
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Constant(20),
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Constant(22),
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Binary(Operator::Add, 0, 1),
            },
            Instruction {
                ty: ValueType::Bool,
                source: None,
                operation: Operation::Compare(Comparison::Equal, 2, 0),
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Constant(0),
            },
            Instruction {
                ty: ValueType::Int,
                source: None,
                operation: Operation::Binary(Operator::Divide, 2, 4),
            },
        ],
        state: 2,
        reply: 3,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(42)
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Constant(0)
    ));
    assert!(matches!(
        function.instructions[5].operation,
        Operation::Binary(Operator::Divide, 2, 4)
    ));
}

#[test]
fn float_folding_uses_ieee_semantics_without_integer_bit_patterns() {
    let mut function = Function {
        instructions: vec![
            inst(
                ValueType::Float,
                Operation::Constant(0.1f64.to_bits() as i64),
            ),
            inst(
                ValueType::Float,
                Operation::Constant(0.2f64.to_bits() as i64),
            ),
            inst(ValueType::Float, Operation::Binary(Operator::Add, 0, 1)),
            inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 2, 2)),
            inst(ValueType::Bool, Operation::Compare(Comparison::Less, 0, 1)),
            inst(ValueType::Float, Operation::Negate(0)),
            inst(
                ValueType::Float,
                Operation::Constant(f64::NAN.to_bits() as i64),
            ),
            inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 6, 6)),
            inst(
                ValueType::Bool,
                Operation::Compare(Comparison::NotEqual, 6, 6),
            ),
            inst(ValueType::Float, Operation::Binary(Operator::Add, 0, 6)),
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(value) if value == (0.1f64 + 0.2f64).to_bits() as i64
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[5].operation,
        Operation::Constant(value) if value == (-0.1f64).to_bits() as i64
    ));
    // NaN is never reflexive and produces NaN results that keep runtime payloads.
    assert!(matches!(
        function.instructions[7].operation,
        Operation::Constant(0)
    ));
    assert!(matches!(
        function.instructions[8].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[9].operation,
        Operation::Binary(Operator::Add, 0, 6)
    ));
}

fn inst(ty: ValueType, operation: Operation) -> Instruction {
    Instruction {
        ty,
        operation,
        source: None,
    }
}

fn int(operation: Operation) -> Instruction {
    inst(ValueType::Int, operation)
}

#[test]
fn folds_subtract_multiply_divide_remainder_and_negate_when_safe() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(10)),
            int(Operation::Constant(3)),
            int(Operation::Binary(Operator::Subtract, 0, 1)),
            int(Operation::Binary(Operator::Multiply, 0, 1)),
            int(Operation::Binary(Operator::Divide, 0, 1)),
            int(Operation::Binary(Operator::Remainder, 0, 1)),
            int(Operation::Negate(0)),
        ],
        state: 2,
        reply: 2,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(7)
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Constant(30)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Constant(3)
    ));
    assert!(matches!(
        function.instructions[5].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Constant(-10)
    ));
}

#[test]
fn never_folds_add_subtract_or_multiply_overflow() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(i64::MAX)),
            int(Operation::Constant(1)),
            int(Operation::Binary(Operator::Add, 0, 1)),
            int(Operation::Constant(i64::MIN)),
            int(Operation::Binary(Operator::Subtract, 3, 1)),
            int(Operation::Constant(i64::MAX)),
            int(Operation::Binary(Operator::Multiply, 5, 5)),
        ],
        state: 2,
        reply: 2,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Binary(Operator::Add, 0, 1)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Binary(Operator::Subtract, 3, 1)
    ));
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Binary(Operator::Multiply, 5, 5)
    ));
}

#[test]
fn never_folds_min_negation_or_min_divide_or_remainder_by_negative_one() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(i64::MIN)),
            int(Operation::Negate(0)),
            int(Operation::Constant(-1)),
            int(Operation::Binary(Operator::Divide, 0, 2)),
            int(Operation::Binary(Operator::Remainder, 0, 2)),
        ],
        state: 1,
        reply: 1,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[1].operation,
        Operation::Negate(0)
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Binary(Operator::Divide, 0, 2)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Binary(Operator::Remainder, 0, 2)
    ));
}

#[test]
fn never_folds_division_or_remainder_by_zero() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(10)),
            int(Operation::Constant(0)),
            int(Operation::Binary(Operator::Divide, 0, 1)),
            int(Operation::Binary(Operator::Remainder, 0, 1)),
        ],
        state: 2,
        reply: 2,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Binary(Operator::Divide, 0, 1)
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Binary(Operator::Remainder, 0, 1)
    ));
}

#[test]
fn folds_every_comparison_operator() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(5)),
            int(Operation::Constant(3)),
            inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 0, 0)),
            inst(
                ValueType::Bool,
                Operation::Compare(Comparison::NotEqual, 0, 1),
            ),
            inst(ValueType::Bool, Operation::Compare(Comparison::Less, 0, 1)),
            inst(
                ValueType::Bool,
                Operation::Compare(Comparison::LessEqual, 0, 0),
            ),
            inst(
                ValueType::Bool,
                Operation::Compare(Comparison::Greater, 0, 1),
            ),
            inst(
                ValueType::Bool,
                Operation::Compare(Comparison::GreaterEqual, 1, 0),
            ),
        ],
        state: 0,
        reply: 2,
    };
    fold_constants(&mut function);
    let expected = [1i64, 1, 0, 1, 1, 0];
    for (position, value) in expected.into_iter().enumerate() {
        assert!(
            matches!(
                function.instructions[position + 2].operation,
                Operation::Constant(v) if v == value
            ),
            "comparison {} should fold to {value}",
            position + 2
        );
    }
}

#[test]
fn folding_propagates_through_chained_dependent_operations() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(2)),
            int(Operation::Constant(3)),
            int(Operation::Binary(Operator::Add, 0, 1)),
            int(Operation::Constant(4)),
            int(Operation::Binary(Operator::Multiply, 2, 3)),
            int(Operation::Negate(4)),
            inst(ValueType::Bool, Operation::Compare(Comparison::Less, 5, 0)),
        ],
        state: 5,
        reply: 6,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Constant(20)
    ));
    assert!(matches!(
        function.instructions[5].operation,
        Operation::Constant(-20)
    ));
    // -20 < 2 is true.
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Constant(1)
    ));
}

#[test]
fn folds_null_pid_and_comparisons_over_it() {
    let mut function = Function {
        instructions: vec![
            inst(ValueType::Pid, Operation::NullPid),
            inst(ValueType::Pid, Operation::NullPid),
            inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 0, 1)),
        ],
        state: 2,
        reply: 2,
    };
    fold_constants(&mut function);
    // NullPid itself keeps its operation form; its zero value only
    // propagates into dependent folds.
    assert!(matches!(
        function.instructions[0].operation,
        Operation::NullPid
    ));
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(1)
    ));
}

#[test]
fn leaves_operations_with_unknown_operands_and_non_scalar_ops_untouched() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(2)),
            int(Operation::State),
            int(Operation::Binary(Operator::Add, 0, 1)),
            inst(ValueType::ListRef(0), Operation::EmptyInts),
            int(Operation::HeadInt(3)),
            int(Operation::Binary(Operator::Add, 0, 4)),
        ],
        state: 1,
        reply: 5,
    };
    let before = function.instructions.len();
    fold_constants(&mut function);
    assert_eq!(function.instructions.len(), before);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Binary(Operator::Add, 0, 1)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::HeadInt(3)
    ));
    assert!(matches!(
        function.instructions[5].operation,
        Operation::Binary(Operator::Add, 0, 4)
    ));
}

#[test]
fn preserves_instruction_count_and_positions() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(1)),
            int(Operation::Constant(2)),
            int(Operation::Binary(Operator::Add, 0, 1)),
            int(Operation::Constant(0)),
            int(Operation::Binary(Operator::Divide, 2, 3)),
        ],
        state: 2,
        reply: 4,
    };
    fold_constants(&mut function);
    assert_eq!(function.instructions.len(), 5);
    assert_eq!(function.state, 2);
    assert_eq!(function.reply, 4);
    // The folded add becomes a constant in place; the divide-by-zero stays
    // a binary operation at the same index so fault reporting is exact.
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(3)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Binary(Operator::Divide, 2, 3)
    ));
}

#[test]
fn folds_reflexive_comparisons_and_known_list_emptiness() {
    let mut function = Function {
        instructions: vec![
            int(Operation::State),
            inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 0, 0)),
            inst(
                ValueType::Bool,
                Operation::Compare(Comparison::NotEqual, 0, 0),
            ),
            inst(ValueType::Bool, Operation::Compare(Comparison::Less, 0, 0)),
            inst(
                ValueType::Bool,
                Operation::Compare(Comparison::LessEqual, 0, 0),
            ),
            inst(ValueType::ListRef(0), Operation::EmptyInts),
            inst(ValueType::Bool, Operation::IsEmptyInts(5)),
            inst(ValueType::ListRef(0), Operation::PrependInt(0, 5)),
            inst(ValueType::Bool, Operation::IsEmptyInts(7)),
        ],
        state: 0,
        reply: 1,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[1].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(0)
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Constant(0)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[8].operation,
        Operation::Constant(0)
    ));
}

#[test]
fn optimize_function_prunes_nested_constant_branches_and_propagates_multi_phi_merges() {
    // Outer condition is true (Constant(1)); inner condition is false (Constant(0)).
    // Also merges two outputs (EndIf + PhiValue(1)) and feeds downstream addition.
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(10)),                                       // 0
            int(Operation::Constant(10)),                                       // 1
            inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 0, 1)), // 2 -> true
            inst(ValueType::Unit, Operation::If(2)),                            // 3
            inst(ValueType::Bool, Operation::Constant(0)),                      // 4 -> false
            inst(ValueType::Unit, Operation::If(4)),                            // 5
            int(Operation::Binary(Operator::Divide, 0, 4)),                     // 6 (dead 10 / 0!)
            int(Operation::Constant(999)),                                      // 7
            inst(ValueType::Unit, Operation::Else(vec![6, 7])),                 // 8
            int(Operation::Constant(32)),                                       // 9
            int(Operation::Constant(5)),                                        // 10
            int(Operation::EndIf(vec![9, 10])),                                 // 11 (val0 = 32)
            int(Operation::PhiValue(1)),                                        // 12 (val1 = 5)
            inst(ValueType::Unit, Operation::Else(vec![11, 12])),               // 13
            int(Operation::Constant(777)),                                      // 14
            int(Operation::Constant(888)),                                      // 15
            int(Operation::EndIf(vec![14, 15])),                                // 16
            int(Operation::PhiValue(1)),                                        // 17
            int(Operation::Binary(Operator::Add, 16, 17)),                      // 18 -> 32 + 5 = 37
        ],
        state: 17,
        reply: 18,
    };
    super::optimize_function(&mut function);
    assert!(
        !function.instructions.iter().any(|inst| matches!(
            inst.operation,
            Operation::If(_) | Operation::Else(_) | Operation::EndIf(_) | Operation::PhiValue(_)
        )),
        "all constant branches and phi nodes should be eliminated"
    );
    assert!(matches!(
        function.instructions[function.state].operation,
        Operation::Constant(5)
    ));
    assert!(matches!(
        function.instructions[function.reply].operation,
        Operation::Constant(37)
    ));
}

#[test]
fn fold_constants_propagates_identical_branch_constants_and_prunes_trivial_merges() {
    let mut function = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Argument(0)), // 0 (dynamic cond)
            inst(ValueType::Unit, Operation::If(0)),       // 1
            int(Operation::Constant(21)),                  // 2
            inst(ValueType::Unit, Operation::Else(vec![2])), // 3
            int(Operation::Constant(21)),                  // 4
            int(Operation::EndIf(vec![4])),                // 5 -> known 21!
            int(Operation::Constant(21)),                  // 6
            inst(ValueType::Bool, Operation::Compare(Comparison::Equal, 5, 6)), // 7 -> true!
            inst(ValueType::Unit, Operation::If(7)),       // 8
            int(Operation::Binary(Operator::Add, 5, 6)),   // 9 -> 42!
            inst(ValueType::Unit, Operation::Else(vec![9])), // 10
            int(Operation::Constant(0)),                   // 11
            int(Operation::EndIf(vec![11])),               // 12
            // Trivial empty identical-arm branch:
            inst(ValueType::Unit, Operation::If(0)), // 13
            inst(ValueType::Unit, Operation::Else(vec![12])), // 14
            int(Operation::EndIf(vec![12])),         // 15
        ],
        state: 15,
        reply: 15,
    };
    super::optimize_function(&mut function);
    // Only the first dynamic `If(0)` remains; the second `If(7)` (folded true)
    // and third trivial `If(0)` (empty identical arms) are both pruned.
    let if_count = function
        .instructions
        .iter()
        .filter(|inst| matches!(inst.operation, Operation::If(_)))
        .count();
    assert_eq!(if_count, 1);
    assert!(matches!(
        function.instructions[function.reply].operation,
        Operation::Constant(42)
    ));
}

#[test]
fn folds_divide_and_remainder_with_negative_operands_using_truncation() {
    // Rust integer division truncates toward zero and remainder follows
    // the dividend's sign; folding must preserve those exact semantics.
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(-10)),
            int(Operation::Constant(3)),
            int(Operation::Binary(Operator::Divide, 0, 1)),
            int(Operation::Binary(Operator::Remainder, 0, 1)),
            int(Operation::Constant(10)),
            int(Operation::Constant(-3)),
            int(Operation::Binary(Operator::Divide, 4, 5)),
            int(Operation::Binary(Operator::Remainder, 4, 5)),
        ],
        state: 2,
        reply: 2,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(-3)
    ));
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Constant(-1)
    ));
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Constant(-3)
    ));
    assert!(matches!(
        function.instructions[7].operation,
        Operation::Constant(1)
    ));
}

#[test]
fn folds_is_empty_ints_over_prepend_ref() {
    let mut function = Function {
        instructions: vec![
            int(Operation::State),
            inst(ValueType::ListRef(0), Operation::EmptyInts),
            inst(ValueType::ListRef(0), Operation::PrependRef(1, 1)),
            inst(ValueType::Bool, Operation::IsEmptyInts(2)),
        ],
        state: 0,
        reply: 3,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[3].operation,
        Operation::Constant(0)
    ));
}

#[test]
fn differing_branch_constants_do_not_propagate_through_endif() {
    let mut function = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Argument(0)), // 0 (dynamic)
            inst(ValueType::Unit, Operation::If(0)),       // 1
            int(Operation::Constant(1)),                   // 2
            inst(ValueType::Unit, Operation::Else(vec![2])), // 3
            int(Operation::Constant(2)),                   // 4
            int(Operation::EndIf(vec![4])),                // 5
            int(Operation::Binary(Operator::Add, 5, 2)),   // 6
        ],
        state: 6,
        reply: 6,
    };
    fold_constants(&mut function);
    // The merge value is not constant (1 vs 2 differ), so downstream
    // arithmetic cannot fold either.
    assert!(matches!(
        function.instructions[5].operation,
        Operation::EndIf(_)
    ));
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Binary(Operator::Add, 5, 2)
    ));
}

#[test]
fn constant_zero_condition_prunes_to_the_else_arm() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(0)),                     // 0 -> false
            inst(ValueType::Unit, Operation::If(0)),         // 1
            int(Operation::Constant(11)),                    // 2 then arm
            inst(ValueType::Unit, Operation::Else(vec![2])), // 3
            int(Operation::Constant(22)),                    // 4 else arm
            int(Operation::EndIf(vec![4])),                  // 5
        ],
        state: 5,
        reply: 5,
    };
    super::optimize_function(&mut function);
    assert!(
        !function.instructions.iter().any(|inst| matches!(
            inst.operation,
            Operation::If(_) | Operation::Else(_) | Operation::EndIf(_)
        )),
        "the constant-false branch should be eliminated entirely"
    );
    // Only the constant and the else-arm value survive.
    assert_eq!(function.instructions.len(), 2);
    assert!(matches!(
        function.instructions[function.reply].operation,
        Operation::Constant(22)
    ));
}

#[test]
fn nonzero_constant_condition_prunes_to_the_then_arm() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(7)),                     // 0 -> truthy
            inst(ValueType::Unit, Operation::If(0)),         // 1
            int(Operation::Constant(11)),                    // 2 then arm
            inst(ValueType::Unit, Operation::Else(vec![2])), // 3
            int(Operation::Binary(Operator::Divide, 2, 0)),  // 4 dead fault!
            int(Operation::EndIf(vec![4])),                  // 5
        ],
        state: 5,
        reply: 5,
    };
    super::optimize_function(&mut function);
    assert!(!function.instructions.iter().any(|inst| matches!(
        inst.operation,
        Operation::If(_) | Operation::Else(_) | Operation::EndIf(_)
    )));
    assert!(matches!(
        function.instructions[function.reply].operation,
        Operation::Constant(11)
    ));
    // The dead else arm carrying the division disappears wholesale.
    assert!(
        !function
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Binary(Operator::Divide, _, _)))
    );
}

#[test]
fn dynamic_condition_keeps_both_arms_intact() {
    let mut function = Function {
        instructions: vec![
            inst(ValueType::Bool, Operation::Argument(0)),
            inst(ValueType::Unit, Operation::If(0)),
            int(Operation::Constant(1)),
            inst(ValueType::Unit, Operation::Else(vec![2])),
            int(Operation::Constant(2)),
            int(Operation::EndIf(vec![4])),
        ],
        state: 5,
        reply: 5,
    };
    let before = function.instructions.len();
    super::optimize_function(&mut function);
    assert_eq!(function.instructions.len(), before);
    assert_eq!(function.reply, 5);
}

#[test]
fn nested_branches_inside_pruned_else_arm_are_removed_recursively() {
    // Outer condition false: the entire then arm, including its nested
    // branch structure, must be dropped along with it.
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(0)),                     // 0 -> false
            inst(ValueType::Unit, Operation::If(0)),         // 1
            int(Operation::Constant(1)),                     // 2 nested cond
            inst(ValueType::Unit, Operation::If(2)),         // 3
            int(Operation::Constant(10)),                    // 4
            inst(ValueType::Unit, Operation::Else(vec![4])), // 5
            int(Operation::Constant(20)),                    // 6
            int(Operation::EndIf(vec![6])),                  // 7
            inst(ValueType::Unit, Operation::Else(vec![7])), // 8
            int(Operation::Constant(30)),                    // 9
            int(Operation::EndIf(vec![9])),                  // 10
        ],
        state: 10,
        reply: 10,
    };
    super::optimize_function(&mut function);
    assert!(
        !function.instructions.iter().any(|inst| matches!(
            inst.operation,
            Operation::If(_) | Operation::Else(_) | Operation::EndIf(_)
        )),
        "nested dead branches must vanish with their enclosing arm"
    );
    assert!(matches!(
        function.instructions[function.reply].operation,
        Operation::Constant(30)
    ));
}

#[test]
fn multiply_and_negate_edge_values_fold_when_they_do_not_overflow() {
    let mut function = Function {
        instructions: vec![
            int(Operation::Constant(0)),
            int(Operation::Constant(i64::MAX)),
            int(Operation::Binary(Operator::Multiply, 0, 1)),
            int(Operation::Constant(-1)),
            int(Operation::Binary(Operator::Multiply, 3, 3)),
            int(Operation::Constant(i64::MIN)),
            int(Operation::Binary(Operator::Multiply, 5, 0)),
            int(Operation::Negate(3)),
        ],
        state: 2,
        reply: 2,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[2].operation,
        Operation::Constant(0)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Constant(1)
    ));
    // i64::MIN * 0 fits, so it folds.
    assert!(matches!(
        function.instructions[6].operation,
        Operation::Constant(0)
    ));
    assert!(matches!(
        function.instructions[7].operation,
        Operation::Constant(1)
    ));
}

#[test]
fn folds_string_literal_length_equality_and_in_bounds_char_reads() {
    let mut function = Function {
        instructions: vec![
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("hé😀".into()),
            ), // 0
            int(Operation::StringLen(0)), // 1
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("hé😀".into()),
            ), // 2
            inst(
                ValueType::StringRef,
                Operation::StringLiteral("other".into()),
            ), // 3
            inst(ValueType::Bool, Operation::EqualStrings(0, 2)), // 4
            inst(ValueType::Bool, Operation::EqualStrings(0, 3)), // 5
            int(Operation::Constant(1)),  // 6
            int(Operation::Constant(1)),  // 7
            int(Operation::Binary(Operator::Add, 6, 7)), // 8
            int(Operation::StringAt(0, 8)), // 9
            int(Operation::Constant(3)),  // 10
            int(Operation::StringAt(0, 10)), // 11
            int(Operation::Constant(-1)), // 12
            int(Operation::StringAt(0, 12)), // 13
            inst(ValueType::Bool, Operation::EqualStrings(0, 0)), // 14
            int(Operation::State),        // 15
            int(Operation::StringAt(0, 15)), // 16
        ],
        state: 0,
        reply: 0,
    };
    fold_constants(&mut function);
    assert!(matches!(
        function.instructions[1].operation,
        Operation::Constant(3)
    ));
    assert!(matches!(
        function.instructions[4].operation,
        Operation::Constant(1)
    ));
    assert!(matches!(
        function.instructions[5].operation,
        Operation::Constant(0)
    ));
    assert!(matches!(
        function.instructions[8].operation,
        Operation::Constant(2)
    ));
    assert!(matches!(
        function.instructions[9].operation,
        Operation::Constant(value) if value == 0x1F600
    ));
    // Out-of-bounds and negative indices keep the runtime fault.
    assert!(matches!(
        function.instructions[11].operation,
        Operation::StringAt(0, 10)
    ));
    assert!(matches!(
        function.instructions[13].operation,
        Operation::StringAt(0, 12)
    ));
    assert!(matches!(
        function.instructions[14].operation,
        Operation::Constant(1)
    ));
    // An unknown index cannot fold.
    assert!(matches!(
        function.instructions[16].operation,
        Operation::StringAt(0, 15)
    ));
}
