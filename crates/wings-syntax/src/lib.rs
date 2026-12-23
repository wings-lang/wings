pub mod ast;
pub mod format;
mod lexer;
mod parser;
mod string;

pub use lexer::{
    DOWN_MODIFIER, KEYWORDS, REPLY_MODIFIER, SUPERVISOR_MODIFIER, Token, TokenKind,
    is_valid_identifier, lex,
};
pub use parser::generics::{Generics, TemplateShape, type_key};
use wings_source::{Diagnostic, Span};

pub const MAX_SOURCE_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug)]
pub struct Parse {
    pub program: ast::Program,
    pub diagnostics: Vec<Diagnostic>,
}

pub fn parse(text: &str) -> Parse {
    let (mut parsed, mut generics) = parse_module(text);
    generics.specialize(text, &mut parsed, |_, _, _| {});
    parsed
}

pub fn parse_module(text: &str) -> (Parse, Generics) {
    if text.len() > MAX_SOURCE_BYTES {
        return (
            Parse {
                program: ast::Program::default(),
                diagnostics: vec![Diagnostic::error(
                    "S002",
                    "source exceeds the 1 MiB frontend limit",
                    Span::new(0, 0),
                )],
            },
            Generics::default(),
        );
    }
    let (tokens, diagnostics) = lex(text);
    parser::parse(text, &tokens, diagnostics)
}

#[cfg(test)]
mod duration_tests {
    use super::ast::*;
    use super::*;

    #[test]
    fn parses_duration_and_size_literals_and_rejects_overflow() {
        let src = r#"
actor Clock {
  state x = 0
  on tick -> int {
    let a = 10ms
    let b = 2s
    let c = 1m
    let d = 1h
    let e = 1_500ms
    let f = 64KiB
    let g = 16MiB
    0
  }
}
"#;
        let parsed = parse(src);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let values: Vec<(u8, i64)> = parsed.program.actors[0].handlers[0]
            .body
            .statements
            .iter()
            .map(|stmt| match stmt {
                Statement::Let {
                    value:
                        Expr {
                            kind: ExprKind::Duration(v),
                            ..
                        },
                    ..
                } => (0, *v),
                Statement::Let {
                    value:
                        Expr {
                            kind: ExprKind::Size(v),
                            ..
                        },
                    ..
                } => (1, *v),
                other => panic!("unexpected stmt: {other:?}"),
            })
            .collect();
        assert_eq!(
            values,
            vec![
                (0, 10),
                (0, 2_000),
                (0, 60_000),
                (0, 3_600_000),
                (0, 1_500),
                (1, 65_536),
                (1, 16_777_216),
            ]
        );

        let overflow = parse("actor A { state x = 0\n on go -> duration => 9999999999999h }");
        assert!(overflow.diagnostics.iter().any(|d| d.code == "S004"));
        let size_overflow = parse("actor A { state x = 0\n on go -> size => 9999999999999MiB }");
        assert!(size_overflow.diagnostics.iter().any(|d| d.code == "S004"));
    }
}
