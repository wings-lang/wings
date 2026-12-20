use wings_sema::analyze;

fn with_actor(decl: &str) -> String {
    format!("{decl}\nactor P {{ on ping {{}} }}")
}

fn assert_error(decl: &str, code: &str, fragment: &str) {
    let text = with_actor(decl);
    let analysis = analyze(&text);
    let found = analysis
        .diagnostics
        .iter()
        .any(|d| d.code == code && d.message.contains(fragment));
    assert!(
        found,
        "expected {code} containing {fragment:?} for {decl:?}, got {:?}",
        analysis.diagnostics
    );
}

fn assert_clean(decl: &str) {
    let text = with_actor(decl);
    let analysis = analyze(&text);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics for {decl:?}: {:?}",
        analysis.diagnostics
    );
}

#[test]
fn type_alias_and_const_name_declaration_rules_report_t020_t004_and_t002() {
    assert_error("type bad = int", "T020", "PascalCase");
    assert_error(
        "type Dup = int\ntype Dup = int",
        "T004",
        "duplicate or reserved type alias",
    );
    assert_error(
        "type Reply = int",
        "T004",
        "duplicate or reserved type alias",
    );
    assert_error("type A = B\ntype B = A", "T002", "cyclic type alias");

    assert_error("const _ = 1", "T004", "invalid const name");
    assert_error(
        "const X = 1\nconst X = 2",
        "T004",
        "duplicate or reserved const name",
    );
    assert_error(
        "const ExitReason = 1",
        "T004",
        "duplicate or reserved const name",
    );
}

#[test]
fn const_declaration_types_and_expression_shapes_report_t023() {
    assert_error(
        "const X: str = 1",
        "T023",
        "const type must be int, float or bool",
    );
    assert_error(
        "const X = \"hello\"",
        "T023",
        "const initializer must be a constant int or bool expression",
    );
    assert_error(
        "const X = 1 ?? 2",
        "T023",
        "unsupported operator in const expression",
    );
    assert_error(
        "const X = NOPE",
        "T023",
        "unknown const 'NOPE' in constant expression",
    );

    let nested = format!("const X = {}1", "-".repeat(70));
    assert_error(
        &nested,
        "T021",
        "const expression nesting exceeds the 64-level limit",
    );
}

#[test]
fn const_integer_arithmetic_overflow_and_division_errors_report_t023() {
    assert_error(
        "const X = 9223372036854775807 + 1",
        "T023",
        "integer overflow",
    );
    assert_error(
        "const X = -9223372036854775807 - 2",
        "T023",
        "integer overflow",
    );
    assert_error(
        "const X = 9223372036854775807 * 2",
        "T023",
        "integer overflow",
    );
    assert_error("const X = 1 / 0", "T023", "division by zero");
    assert_error("const X = 1 % 0", "T023", "remainder by zero");
    assert_error("const X = 1 << 64", "T023", "shift amount");
    assert_error("const X = 1 >> 64", "T023", "shift amount");
    assert_error(
        "const MIN = -9223372036854775807 - 1\nconst X = MIN / -1",
        "T023",
        "integer overflow",
    );
    assert_error(
        "const MIN = -9223372036854775807 - 1\nconst X = MIN % -1",
        "T023",
        "integer overflow",
    );
    assert_error(
        "const MIN = -9223372036854775807 - 1\nconst X = -MIN",
        "T023",
        "integer overflow",
    );
}

#[test]
fn const_boolean_and_operand_type_errors_report_t005() {
    assert_error("const X = !1", "T005", "expected bool, found int");
    assert_error("const X = 1 && 2", "T005", "expected bool, found int");
    assert_error("const X = true && 1", "T005", "expected bool, found int");
    assert_error(
        "const X = 1 == true",
        "T005",
        "cannot compare int with bool",
    );
    assert_error("const X = true + 1", "T005", "expected int, found bool");
    assert_error("const X = 1 + true", "T005", "expected int, found bool");
    assert_error("const X = -true", "T005", "expected int, found bool");
    assert_error("const X = true + 1.0", "T005", "expected float, found bool");
    assert_error("const X = 1.0 + true", "T005", "expected float, found bool");
}

#[test]
fn const_valid_arithmetic_comparison_and_boolean_operators_evaluate_cleanly() {
    for decl in [
        "const X = 7 - 3",
        "const X = 6 * 7",
        "const X = 6 / 2",
        "const X = 7 % 4",
        "const X = 6 & 3",
        "const X = 6 | 3",
        "const X = 6 ^ 3",
        "const X = 1 << 3",
        "const X = 16 >> 2",
        "const X = 1 < 2",
        "const X = 1 <= 2",
        "const X = 2 > 1",
        "const X = 2 >= 1",
        "const X = 1 == 1",
        "const X = 1 != 2",
        "const X = true == true",
        "const X = true != false",
        "const X = 1.0 == 1.0",
        "const X = 1.5 + 0.5",
        "const X = 1.5 - 0.5",
        "const X = 1.5 * 2.0",
        "const X = 1.5 / 0.5",
        "const X = 1.5 < 2.0",
        "const X = 1.5 <= 2.0",
        "const X = 2.0 > 1.5",
        "const X = 2.0 >= 1.5",
        "const X = false && 1",
        "const X = true || 1",
        "const X = !true",
        "const X = -1.5",
        "const X = true && false",
        "const X = false || true",
    ] {
        assert_clean(decl);
    }
}
