use wings_syntax::ast::{Expr, ExprKind};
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
