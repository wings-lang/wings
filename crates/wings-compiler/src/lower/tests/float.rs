//! Float lowering tests: literals bitcast into i64 constant slots, arithmetic
//! keeps float operand types, conversions emit their dedicated operations.

use crate::check;
use crate::lower::*;

fn handler<'a>(program: &'a Program, name: &str) -> &'a Handler {
    program
        .handlers
        .iter()
        .find(|handler| handler.name == name)
        .unwrap_or_else(|| panic!("missing handler '{name}'"))
}

fn positions(function: &Function, predicate: impl Fn(&Operation) -> bool) -> Vec<usize> {
    function
        .instructions
        .iter()
        .enumerate()
        .filter(|(_, instruction)| predicate(&instruction.operation))
        .map(|(index, _)| index)
        .collect()
}

fn lower_ok(source: &str) -> Program {
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}\nsource:\n{source}",
        analysis.diagnostics
    );
    lower(&analysis).expect("lowering failed")
}

#[test]
fn float_literals_lower_to_bitcast_constants() {
    let program = lower_ok("actor P { on f -> float => 1.5 }");
    let function = &handler(&program, "f").function;
    let constants = positions(function, |op| matches!(op, Operation::Constant(_)));
    assert!(
        constants.iter().any(|&i| {
            matches!(function.instructions[i].operation, Operation::Constant(v) if v == 1.5f64.to_bits() as i64)
                && function.instructions[i].ty == ValueType::Float
        }),
        "expected a Float-typed bitcast constant"
    );
}

#[test]
fn float_arithmetic_keeps_float_types_and_int_stays_int() {
    let program = lower_ok("actor P { on f(x: float, y: float) -> float => x + y * 2.0 }");
    let function = &handler(&program, "f").function;
    for index in positions(function, |op| matches!(op, Operation::Binary(..))) {
        assert_eq!(
            function.instructions[index].ty,
            ValueType::Float,
            "binary op {index} should produce float"
        );
    }

    let program = lower_ok("actor P { on f(x: int, y: int) -> int => x + y * 2 }");
    let function = &handler(&program, "f").function;
    for index in positions(function, |op| matches!(op, Operation::Binary(..))) {
        assert_eq!(function.instructions[index].ty, ValueType::Int);
    }
}

#[test]
fn conversions_lower_to_dedicated_operations() {
    let program = lower_ok(
        "actor P { on f(x: float) -> int => x.to_int() on g(i: int) -> float => i.to_float() }",
    );
    let function = &handler(&program, "f").function;
    assert_eq!(
        positions(function, |op| matches!(op, Operation::FloatToInt(_))).len(),
        1
    );
    let function = &handler(&program, "g").function;
    assert_eq!(
        positions(function, |op| matches!(op, Operation::IntToFloat(_))).len(),
        1
    );
}

#[test]
fn float_negation_and_string_conversion_lower() {
    let program =
        lower_ok("actor P { on f(x: float) -> float => -x on g(x: float) -> str => x.to_str() }");
    let function = &handler(&program, "f").function;
    let negations = positions(function, |op| matches!(op, Operation::Negate(_)));
    assert_eq!(negations.len(), 1);
    assert_eq!(function.instructions[negations[0]].ty, ValueType::Float);
    let function = &handler(&program, "g").function;
    assert_eq!(
        positions(function, |op| matches!(op, Operation::FloatToString(_))).len(),
        1
    );
}

#[test]
fn float_interpolation_produces_float_format_pieces() {
    let program = lower_ok(r#"actor P { on f(x: float) -> str => f"x={x}" }"#);
    let function = &handler(&program, "f").function;
    let formats = positions(function, |op| matches!(op, Operation::FormatString { .. }));
    assert_eq!(formats.len(), 1);
    let Operation::FormatString { pieces, .. } = &function.instructions[formats[0]].operation
    else {
        unreachable!()
    };
    assert!(
        pieces
            .iter()
            .any(|piece| matches!(piece, FormatPiece::Float(_))),
        "expected a float format piece, got {pieces:?}"
    );
}

#[test]
fn guarded_float_match_lowers_without_optional_presence_checks() {
    let program =
        lower_ok("actor P { on f(x: float) -> int => match x { v if v < 0.0 => 0 - 1, _ => 1 } }");
    let function = &handler(&program, "f").function;
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Less, ..))
    });
    assert_eq!(compares.len(), 1, "the guard comparison must be present");
}

#[test]
fn float_literal_patterns_lower_to_float_comparisons() {
    let program =
        lower_ok("actor P { on f(x: float) -> int => match x { 1.5 => 1, -2.5 => 2, _ => 0 } }");
    let function = &handler(&program, "f").function;
    assert!(
        function.instructions.iter().any(|i| {
            matches!(i.operation, Operation::Constant(v) if v == 1.5f64.to_bits() as i64)
                && i.ty == ValueType::Float
        }),
        "expected a 1.5 float constant"
    );
    assert!(
        function.instructions.iter().any(|i| {
            matches!(i.operation, Operation::Constant(v) if v == (-2.5f64).to_bits() as i64)
                && i.ty == ValueType::Float
        }),
        "expected a -2.5 float constant"
    );
    let compares = positions(function, |op| {
        matches!(op, Operation::Compare(Comparison::Equal, ..))
    });
    assert_eq!(compares.len(), 2, "expected two float equality tests");
}

#[test]
fn float_state_and_constants_lower() {
    let program = lower_ok(
        "const SCALE = 1.5 * 2.0 actor P { state acc: float = 0.0 on f -> float => SCALE + 1.0 }",
    );
    let function = &handler(&program, "f").function;
    assert!(
        function.instructions.iter().any(|i| {
            matches!(i.operation, Operation::Constant(v) if v == 3.0f64.to_bits() as i64)
                && i.ty == ValueType::Float
        }),
        "const-evaluated SCALE should appear as a 3.0 bitcast constant"
    );
}
