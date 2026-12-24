use wings_sema::{Analysis, analyze};

fn checked(text: &str) -> Analysis {
    let analysis = analyze(text);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    analysis
}

fn assert_error(text: &str, code: &str, fragment: &str) {
    let analysis = analyze(text);
    let diagnostic = analysis
        .diagnostics
        .iter()
        .find(|d| d.code == code && d.message.contains(fragment));
    assert!(
        diagnostic.is_some(),
        "expected {code} containing {fragment:?}, got {:?}",
        analysis.diagnostics
    );
}

#[test]
fn float_arithmetic_and_comparisons_typecheck() {
    checked("actor P { on f(x: float, y: float) -> float => x + y * 2.0 - x / y }");
    checked("actor P { on f(x: float, y: float) -> bool => x < y || x >= y }");
    checked("actor P { on f(x: float) -> float => -x }");
    checked("actor P { state acc: float = 0.0 on add(x: float) { acc = acc + x } }");
    checked("actor P { on f(x: float) -> str => f\"value {x}\" }");
    checked("actor P { on f(x: float) -> str => x.to_str() }");
    checked("actor P { on f(x: float) -> int => x.to_int() }");
    checked("actor P { on f(i: int) -> float => i.to_float() }");
    checked("actor P { on f(xs: [float]) -> bool => xs.is_empty() }");
}

#[test]
fn int_float_mixing_is_rejected_without_implicit_conversion() {
    for expr in [
        "x + 1", "1 + x", "x - 1", "x * 2", "x / 2", "x < 1", "1 < x",
    ] {
        assert_error(
            &format!("actor P {{ on f(x: float) {{ let y = {expr} }} }}"),
            "T005",
            "float",
        );
    }
}

#[test]
fn remainder_and_bitwise_reject_float_operands() {
    for expr in ["x % 2.0", "x & 1.0", "x | 1.0", "x ^ 1.0"] {
        assert_error(
            &format!("actor P {{ on f(x: float) {{ let y = {expr} }} }}"),
            "T005",
            "expected int",
        );
    }
}

#[test]
fn float_equality_works_but_cross_type_comparison_fails() {
    checked("actor P { on f(x: float, y: float) -> bool => x == y || x != y }");
    assert_error(
        "actor P { on f(x: float) -> bool => x == 1 }",
        "T005",
        "cannot compare",
    );
}

#[test]
fn float_match_requires_wildcard_coverage_and_supports_guards() {
    checked(r#"actor P { on f(x: float) -> int => match x { v if v < 0.0 => 0 - 1, _ => 1 } }"#);
    assert_error(
        r#"actor P { on f(x: float) -> int => match x { v if v < 0.0 => 0 - 1 } }"#,
        "T005",
        "non-exhaustive",
    );
}

#[test]
fn float_literal_and_const_patterns_require_float_scrutinee_and_fallback() {
    checked(
        r#"const HALF = 0.5
actor P { on f(x: float) -> int => match x { 1.5 => 1, -2.5 => 2, HALF => 3, _ => 0 } }"#,
    );
    assert_error(
        r#"actor P { on f(x: float) -> int => match x { 1.5 => 1 } }"#,
        "T005",
        "non-exhaustive",
    );
    assert_error(
        r#"actor P { on f(x: int) -> int => match x { 1.5 => 1, _ => 0 } }"#,
        "T005",
        "expected float",
    );
    assert_error(
        r#"actor P { on f(x: float) -> int => match x { 1.5 => 1, 1.5 => 2, _ => 0 } }"#,
        "T005",
        "unreachable match arm",
    );
}

#[test]
fn const_float_expressions_evaluate_at_compile_time() {
    checked("const SCALE = 1.5 * 2.0 actor P { on f -> float => SCALE + 1.0 }");
    checked("const NEG = -0.5 actor P { on f -> bool => NEG < 0.0 }");
    assert_error(
        "const BAD = 1.5 + 1 actor P { on ping {} }",
        "T005",
        "expected float",
    );
    assert_error(
        "const BAD = 1.5 % 0.5 actor P { on ping {} }",
        "T005",
        "bitwise",
    );
}

#[test]
fn float_messages_and_replies_are_supported() {
    checked("actor P { on set(x: float) {} on read -> float => 0.0 }");
    checked("actor P { on f(pid: pid<P>) { pid.tell(set(1.5)) } pub on set(x: float) {} }");
}
