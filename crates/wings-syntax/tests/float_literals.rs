use wings_syntax::ast::{ExprKind, MatchPattern};
use wings_syntax::{Parse, TokenKind, lex, parse as parse_program};

fn kinds(text: &str) -> Vec<TokenKind> {
    lex(text)
        .0
        .iter()
        .filter(|token| !token.kind.is_trivia() && token.kind != TokenKind::Eof)
        .map(|token| token.kind)
        .collect()
}

fn parse_ok(text: &str) -> Parse {
    let parse = parse_program(text);
    assert!(
        parse.diagnostics.is_empty(),
        "{text}: {:?}",
        parse.diagnostics
    );
    parse
}

#[test]
fn float_literals_lex_as_float_tokens() {
    for text in [
        "1.5", "0.25", "1_000.5", "1.5e3", "2e3", "1e-3", "1E+2", "1.5e+10",
    ] {
        assert_eq!(kinds(text), vec![TokenKind::Float], "{text}");
    }
}

#[test]
fn integers_with_method_calls_and_ranges_stay_integers() {
    // `1.at(0)` is a method call, not a float literal
    assert_eq!(
        kinds("1.at(0)"),
        vec![
            TokenKind::Integer,
            TokenKind::Dot,
            TokenKind::Identifier,
            TokenKind::LeftParen,
            TokenKind::Integer,
            TokenKind::RightParen,
        ]
    );
    // ranges keep integer endpoints
    assert_eq!(
        kinds("1..5"),
        vec![TokenKind::Integer, TokenKind::DotDot, TokenKind::Integer]
    );
    assert_eq!(
        kinds("1..=5"),
        vec![
            TokenKind::Integer,
            TokenKind::DotDotEqual,
            TokenKind::Integer
        ]
    );
    // a bare trailing dot is not a float: `1.` lexes as integer then dot
    assert_eq!(kinds("1."), vec![TokenKind::Integer, TokenKind::Dot]);
    // exponent requires digits: `1e` is integer + identifier
    assert_eq!(kinds("1e"), vec![TokenKind::Integer, TokenKind::Identifier]);
    // duration suffixes still lex as integers
    assert_eq!(kinds("100ms"), vec![TokenKind::Integer]);
    assert_eq!(kinds("5s"), vec![TokenKind::Integer]);
}

#[test]
fn float_literals_parse_to_float_expressions() {
    let parse = parse_ok("actor P { on f -> float => 1.5 }");
    let wings_syntax::ast::Handler { body, .. } = &parse.program.actors[0].handlers[0];
    let Some(expr) = body.tail.as_ref() else {
        panic!("expected tail expression")
    };
    assert!(matches!(expr.kind, ExprKind::Float(v) if v == 1.5));

    let parse = parse_ok("actor P { on f -> float => -2.5e2 }");
    let wings_syntax::ast::Handler { body, .. } = &parse.program.actors[0].handlers[0];
    let expr = body.tail.as_ref().unwrap();
    assert!(matches!(expr.kind, ExprKind::Float(v) if v == -250.0));
}

#[test]
fn float_literal_overflow_is_a_diagnostic() {
    let parse = parse_program("actor P { on f -> float => 1e400 }");
    assert!(
        parse
            .diagnostics
            .iter()
            .any(|d| d.code == "S004" && d.message.contains("float")),
        "{:?}",
        parse.diagnostics
    );
}

#[test]
fn float_literals_are_rejected_in_match_patterns() {
    let parse = parse_program("actor P { on f(x: float) -> int => match x { 1.5 => 1, _ => 0 } }");
    assert!(
        parse.diagnostics.iter().any(|d| d.code == "S006"),
        "{:?}",
        parse.diagnostics
    );
    // the pattern degrades to a wildcard so parsing continues
    let wings_syntax::ast::Handler { body, .. } = &parse.program.actors[0].handlers[0];
    let Some(expr) = body.tail.as_ref() else {
        panic!("expected tail")
    };
    let ExprKind::Match { arms, .. } = &expr.kind else {
        panic!("expected match")
    };
    assert!(matches!(arms[0].pattern, MatchPattern::Wildcard(_)));
}
