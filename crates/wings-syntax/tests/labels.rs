use wings_syntax::ast::{ExprKind, Statement};
use wings_syntax::{TokenKind, format::format_source, lex, parse};

fn handler_body(source: &str) -> Vec<Statement> {
    let parsed = parse(source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    parsed.program.actors[0].handlers[0].body.statements.clone()
}

#[test]
fn loop_labels_attach_to_all_loop_forms_and_jumps() {
    let statements = handler_body(
        r#"
        actor P {
          on work(xs: [int], map: map<int, int>) {
            'outer: while true { break 'outer }
            'range: for i in 0..3 { continue 'range }
            'list: for x in xs { break 'list }
            'each: for (k, v) in map { continue 'each }
            'binding: while let [head, ..tail] = xs { continue 'binding }
          }
        }
        "#,
    );
    assert_eq!(statements.len(), 5);
    let labels: Vec<_> = statements
        .iter()
        .map(|statement| match statement {
            Statement::While { label, .. }
            | Statement::ForRange { label, .. }
            | Statement::ForList { label, .. }
            | Statement::ForMap { label, .. } => label.as_ref().map(|name| name.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        labels,
        vec![
            Some("outer"),
            Some("range"),
            Some("list"),
            Some("each"),
            Some("binding")
        ]
    );
    let mut jumps = Vec::new();
    for statement in &statements[..4] {
        let (body, expected) = match statement {
            Statement::While { body, .. } => (body, "break"),
            Statement::ForRange { body, .. } => (body, "continue"),
            Statement::ForList { body, .. } => (body, "break"),
            Statement::ForMap { body, .. } => (body, "continue"),
            _ => unreachable!(),
        };
        let (label, keyword) = match &body.tail.as_ref().unwrap().kind {
            ExprKind::Break(label) => (label, "break"),
            ExprKind::Continue(label) => (label, "continue"),
            other => panic!("unexpected jump: {other:?}"),
        };
        assert_eq!(keyword, expected);
        jumps.push(label.as_ref().map(|name| name.text.clone()));
    }
    assert_eq!(
        jumps,
        vec![
            Some("outer".to_string()),
            Some("range".to_string()),
            Some("list".to_string()),
            Some("each".to_string())
        ]
    );
}

#[test]
fn break_and_continue_accept_labels_only_on_the_same_line() {
    let statements = handler_body(
        r#"
        actor P {
          on work {
            'outer: for i in 0..3 {
              break 'outer;
              continue 'outer;
              break;
              continue;
            }
          }
        }
        "#,
    );
    let Statement::ForRange { body, .. } = &statements[0] else {
        panic!("expected for loop")
    };
    let labels: Vec<_> = body
        .statements
        .iter()
        .map(|statement| match statement {
            Statement::Expr(expr) => match &expr.kind {
                ExprKind::Break(label) | ExprKind::Continue(label) => {
                    Some(label.as_ref().map(|name| name.text.as_str()))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    assert_eq!(
        labels,
        vec![
            Some(Some("outer")),
            Some(Some("outer")),
            Some(None),
            Some(None)
        ]
    );
    let broken = parse("actor P { on work { break\n'outer } }");
    assert!(!broken.diagnostics.is_empty());
}

#[test]
fn labels_lex_as_quoted_identifiers_and_format_round_trip() {
    let (tokens, diagnostics) = lex("'outer");
    assert!(diagnostics.is_empty());
    assert_eq!(tokens[0].kind, TokenKind::Label);
    let (_, invalid) = lex("'");
    assert!(!invalid.is_empty());
    let source = "actor P { on work { 'outer: while true { break 'outer } } }";
    let formatted = format_source(source).unwrap();
    assert!(formatted.contains("'outer: while true"));
    assert!(formatted.contains("break 'outer"));
    let reparsed = parse(&formatted);
    assert!(
        reparsed.diagnostics.is_empty(),
        "{:?}",
        reparsed.diagnostics
    );
}

#[test]
fn labels_must_precede_a_loop() {
    let parsed = parse("actor P { on work { 'outer: let x = 1 } }");
    assert!(
        parsed.diagnostics.iter().any(|diagnostic| diagnostic
            .message
            .contains("loop labels must precede a while or for loop")),
        "{:?}",
        parsed.diagnostics
    );
}
