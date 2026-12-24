use wings_syntax::ast::{Expr, ExprKind, Statement, TypeExpr, TypeKind};
use wings_syntax::parse;

fn expression(source: &str) -> Expr {
    let full = format!("actor P {{ on f -> int => {source} }}");
    let parsed = parse(&full);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    *parsed.program.actors[0].handlers[0]
        .body
        .tail
        .clone()
        .unwrap()
}

#[test]
fn range_slice_parses_half_open_and_rejects_inclusive_or_unbounded() {
    let ExprKind::Slice {
        receiver,
        start,
        end,
    } = expression("buf[..4]").kind
    else {
        panic!("expected slice");
    };
    assert!(matches!(receiver.kind, ExprKind::Name(_)));
    assert!(start.is_none());
    assert!(end.is_some());

    let ExprKind::Slice { start, end, .. } = expression("buf[4..12]").kind else {
        panic!("expected slice");
    };
    assert!(start.is_some());
    assert!(end.is_some());

    let ExprKind::Slice { start, end, .. } = expression("buf[12..]").kind else {
        panic!("expected slice");
    };
    assert!(start.is_some());
    assert!(end.is_none());

    for bad in [
        "actor A { on f(b: bytes) -> bytes => b[..] }",
        "actor A { on f(b: bytes) -> bytes => b[1..=3] }",
        "actor A { on f(b: bytes) -> bytes => b[..=3] }",
    ] {
        let parsed = parse(bad);
        assert!(
            !parsed.diagnostics.is_empty(),
            "expected parse error for `{bad}`"
        );
    }
}

#[test]
fn list_comprehension_omits_tail_type_and_supports_if_let_chain() {
    let ExprKind::ListComprehension {
        binding,
        conditions,
        ..
    } = expression("[for x in xs if x > 0 => x * 2]").kind
    else {
        panic!("expected list comprehension");
    };
    assert_eq!(binding.text, "x");
    assert_eq!(conditions.len(), 1);
    assert!(conditions[0].0.is_none());

    let ExprKind::ListComprehension {
        binding,
        conditions,
        ..
    } = expression("[for user in users if let score = user.score && score >= 60 => score]").kind
    else {
        panic!("expected list comprehension with if let chain");
    };
    assert_eq!(binding.text, "user");
    assert_eq!(conditions.len(), 2);
    assert!(conditions[0].0.is_some());
    assert!(conditions[1].0.is_none());

    let legacy =
        parse("actor A { on f(xs: [int]) -> [int] => [for x in xs if x > 0 => x * 2: int] }");
    assert!(
        !legacy.diagnostics.is_empty(),
        "expected legacy ': T' comprehension syntax to be rejected"
    );
}

#[test]
fn map_missing_key_assign_parses_struct_path_and_rejects_plain_variable() {
    let ok = parse(
        "struct Cfg { counts: map<int, int> }
         actor A {
           state cfg: Cfg = Cfg { counts: #{} }
           on touch(id: int) {
             cfg.counts[id] ??= 0
             cfg.counts[id] = 1
           }
         }",
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);
    let stmts = &ok.program.actors[0].handlers[0].body.statements;
    assert!(matches!(
        &stmts[0],
        wings_syntax::ast::Statement::MapAssign { target, if_missing: true, .. }
            if target.base.text == "cfg" && target.fields.len() == 1 && target.fields[0].text == "counts"
    ));
    assert!(matches!(
        &stmts[1],
        wings_syntax::ast::Statement::MapAssign { target, if_missing: false, .. }
            if target.base.text == "cfg" && target.fields.len() == 1 && target.fields[0].text == "counts"
    ));

    let bad = parse("actor A { on f() { var x: int? = null; x ??= 1 } }");
    assert!(
        !bad.diagnostics.is_empty(),
        "expected plain variable ??= to be rejected"
    );
}

#[test]
fn const_pattern_and_protocol_enum_parse_correctly() {
    let parsed = parse(
        r#"
const VERSION = 1
enum Opcode: u8 {
    Text = 1,
    Close = 8,
    Ping = 9,
}
fn decode(frame: bytes, tag: int) -> int {
    let <<b"WG", VERSION:u8, op:Opcode, len:u16be, _:bytes(len)>> = frame else { return 0 }
    match tag {
        VERSION => 1
        _ => 2
    }
}
"#,
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.program.enums[0].repr.as_ref().unwrap().text, "u8");
    assert_eq!(parsed.program.enums[0].variants[0].value.unwrap().0, 1);
    assert_eq!(parsed.program.enums[0].variants[1].value.unwrap().0, 8);
    assert_eq!(parsed.program.enums[0].variants[2].value.unwrap().0, 9);
}

#[test]
fn opaque_type_parses_contextually_without_reserving_identifier() {
    let parsed = parse(
        r#"
pub opaque type ConnId = int
opaque type Tag = str
fn f(opaque: int) -> int => opaque
"#,
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    assert_eq!(parsed.program.type_aliases.len(), 2);
    assert!(parsed.program.type_aliases[0].is_pub);
    assert!(parsed.program.type_aliases[0].is_opaque);
    assert!(!parsed.program.type_aliases[1].is_pub);
    assert!(parsed.program.type_aliases[1].is_opaque);
}

#[test]
fn tuple_struct_int_range_patterns_and_let_else_chains_parse() {
    let parsed = parse(
        r#"
struct Point { x: int, y: int }
const LIMIT = 100
fn check(p: (Point, int), opt: int?) -> int {
    let current = opt && current > 0 else { return -1 }
    match p {
        (Point { x: ..0, y }, ..=10) => y
        (Point { x: 0..LIMIT, .. }, 11..=20) => current
        (Point { x: LIMIT.., y: 0 }, _) => 1
        _ => 0
    }
}
"#,
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let stmts = &parsed.program.functions[0].body.statements;
    assert!(matches!(
        &stmts[0],
        wings_syntax::ast::Statement::LetElse { guards, .. } if guards.len() == 1
    ));

    let bad_open = parse("fn f(x: int) -> int { match x { .. => 0 } }");
    assert!(!bad_open.diagnostics.is_empty());
    let bad_incl = parse("fn f(x: int) -> int { match x { 1..= => 0 } }");
    assert!(!bad_incl.diagnostics.is_empty());
}

#[test]
fn function_types_parse_and_non_capturing_closures_emit_function_values() {
    let parsed = parse(
        r#"
        fn apply(f: fn(int, str) -> bool, x: int) -> bool { f(x, "a") }
        fn main() -> int {
            let inc = |x: int| -> int { x + 1 };
            inc(1)
        }
        "#,
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let TypeExpr {
        kind: TypeKind::Function { parameters, result },
        ..
    } = &parsed.program.functions[0].parameters[0].ty
    else {
        panic!("expected function type");
    };
    assert_eq!(parameters.len(), 2);
    assert!(matches!(result.kind, TypeKind::Named(_)));
    let statements = &parsed.program.functions[1].body.statements;
    assert!(statements.iter().any(|statement| matches!(
        statement,
        Statement::Let { value, .. } if matches!(value.kind, ExprKind::FunctionValue { .. })
    )));
}

#[test]
fn capturing_closures_emit_function_values_with_captures() {
    let parsed = parse(
        r#"
        fn main() -> int {
            let delta = 1;
            let add = |x: int| capture(delta: int) -> int { x + delta };
            add(1)
        }
        "#,
    );
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let statements = &parsed.program.functions[0].body.statements;
    assert!(statements.iter().any(|statement| matches!(
        statement,
        Statement::Let { name, value, .. }
            if name.text == "add"
                && matches!(&value.kind, ExprKind::FunctionValue { captures, .. } if captures.len() == 1)
    )));
}
