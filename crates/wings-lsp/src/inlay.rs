use serde_json::{Value, json};
use wings_sema::{SymbolKind, Type};
use wings_source::Position;
use wings_syntax::{TokenKind, lex};

use crate::workspace::Document;

/// Returns type inlay hints for inferred `let` / `var` bindings inside the
/// requested range. Explicitly annotated bindings and pattern bindings are
/// left untouched.
pub(super) fn inlay_hints(document: &Document, params: &Value) -> Value {
    let range = requested_range(document, params);
    let text = document.source.text();
    let (tokens, _) = lex(text);
    let tokens: Vec<_> = tokens
        .into_iter()
        .filter(|token| !token.kind.is_trivia())
        .collect();
    let mut hints = Vec::new();
    for symbol in &document.analysis.symbols {
        if symbol.source != document.analysis.source
            || symbol.kind != SymbolKind::Local
            || symbol.name == "_"
            || matches!(symbol.ty, Type::Unknown)
        {
            continue;
        }
        if let Some((start, end)) = range
            && (symbol.span.end < start || symbol.span.start > end)
        {
            continue;
        }
        let Some(index) = tokens.iter().position(|token| token.span == symbol.span) else {
            continue;
        };
        let Some(previous) = index.checked_sub(1).and_then(|i| tokens.get(i)) else {
            continue;
        };
        if !matches!(previous.kind, TokenKind::Let | TokenKind::Var) {
            continue;
        }
        let annotated = text
            .get(symbol.span.end..)
            .and_then(|rest| rest.chars().find(|ch| !ch.is_whitespace()))
            == Some(':');
        if annotated {
            continue;
        }
        let Some(position) = document.source.position(symbol.span.end) else {
            continue;
        };
        hints.push(json!({
            "position": { "line": position.line, "character": position.character },
            "label": format!(": {}", document.analysis.type_detail(symbol)),
            "kind": 1,
        }));
    }
    Value::Array(hints)
}

fn requested_range(document: &Document, params: &Value) -> Option<(usize, usize)> {
    let start = document
        .source
        .offset(position(params.pointer("/range/start")?)?)?;
    let end = document
        .source
        .offset(position(params.pointer("/range/end")?)?)?;
    Some((start.min(end), start.max(end)))
}

fn position(value: &Value) -> Option<Position> {
    Some(Position {
        line: u32::try_from(value.get("line")?.as_u64()?).ok()?,
        character: u32::try_from(value.get("character")?.as_u64()?).ok()?,
    })
}
