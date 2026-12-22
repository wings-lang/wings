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
        "const type must be int, duration, size, float or bool",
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

#[test]
fn const_patterns_and_protocol_enums_check_values_coverage_and_casing() {
    let valid = analyze(
        r#"
const VERSION = 1
const FLAG = true
enum Opcode: u8 {
    Text = 1,
    Close = 8,
    Ping = 9,
}
fn encode(op: Opcode, body: bytes) -> bytes {
    <<b"WG", VERSION:u8, op:Opcode, body.len():u16be, body:bytes>>
}
fn opcode(frame: bytes) -> Opcode? {
    let <<b"WG", VERSION:u8, op:Opcode, len:u16be, _:bytes(len)>> = frame else { return null }
    op
}
fn check_const(v: int, b: bool, op: Opcode) -> int {
    let a = match v {
        VERSION => 1
        _ => 0
    }
    let c = match b {
        FLAG => 1
        false => 0
    }
    let d = match op {
        Opcode::Text => 1
        Opcode::Close => 2
        Opcode::Ping => 3
    }
    a + c + d
}
"#,
    );
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);

    for (source, expected) in [
        (
            "const VERSION = 1\nfn f(x: int) -> int => match x { VERSOIN => 1, _ => 0 }",
            "unknown const 'VERSOIN'",
        ),
        (
            "const PI = 3.14\nfn f(x: float) -> int => match x { PI => 1, _ => 0 }",
            "float constants are not supported",
        ),
        (
            "const BIG = 300\nfn f(b: bytes) -> int => match b { <<BIG:u8>> => 1, _ => 0 }",
            "out of range for u8",
        ),
        (
            "const VERSION = 1\nfn f(x: int) -> int => match x { VERSION => 1, 1 => 2, _ => 0 }",
            "unreachable match arm",
        ),
        (
            "enum Opcode: u8 { Text = 1 }\nfn f(op: Opcode) -> int => match op { Text => 1, _ => 0 }",
            "qualify enum variants",
        ),
        (
            "fn f(x: int) -> int => match x { frameId => frameId }",
            "snake_case",
        ),
        (
            "enum Bad: u8 { A = 1, B = 1 }",
            "duplicate protocol enum variant value",
        ),
        ("enum Bad: u8 { A = 256 }", "out of range for u8"),
        ("enum Bad: u8 { A }", "explicit integer value"),
        ("enum Bad: u8 { A(int) = 1 }", "cannot carry payload"),
        ("enum Bad { A = 1 }", "require a representation"),
        (
            "enum Plain { A }\nfn f(p: Plain) -> bytes => <<p:Plain>>",
            "not a protocol enum",
        ),
    ] {
        let analysis = analyze(source);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|d| d.message.contains(expected)),
            "expected {expected:?} for `{source}`, got {:?}",
            analysis.diagnostics
        );
    }
}
