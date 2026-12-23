use serde_json::{Value, json};
use wings_sema::Type;
use wings_syntax::{TokenKind, lex};

use crate::workspace::Document;

/// Returns signature help for a direct function call containing `offset`.
/// Method calls, generic calls, and non-call parentheses return `null`.
pub(super) fn signature_help(document: &Document, offset: usize) -> Value {
    let (tokens, _) = lex(document.source.text());
    let tokens: Vec<_> = tokens
        .into_iter()
        .filter(|token| !token.kind.is_trivia())
        .collect();
    let cursor = tokens
        .iter()
        .position(|token| token.span.start >= offset)
        .unwrap_or(tokens.len());
    let Some(last) = tokens[..cursor].last() else {
        return Value::Null;
    };
    if last.kind == TokenKind::RightParen {
        return Value::Null;
    }
    let mut open = None;
    let mut depth = 0usize;
    let mut index = cursor;
    while index > 0 {
        index -= 1;
        match tokens[index].kind {
            TokenKind::RightParen => depth += 1,
            TokenKind::LeftParen if depth > 0 => depth -= 1,
            TokenKind::LeftParen => {
                let Some(callee) = index.checked_sub(1).and_then(|i| tokens.get(i)) else {
                    continue;
                };
                if callee.kind != TokenKind::Identifier {
                    continue;
                }
                if index >= 2 && tokens[index - 2].kind == TokenKind::Dot {
                    return Value::Null;
                }
                if index >= 2 && tokens[index - 2].kind == TokenKind::Fn {
                    return Value::Null;
                }
                open = Some((index, callee.span.start));
                break;
            }
            _ => {}
        }
    }
    let Some((open, callee_start)) = open else {
        return Value::Null;
    };
    let Some(symbol) = document.analysis.symbol_at(callee_start) else {
        return Value::Null;
    };
    let Type::Function { parameters, .. } = &symbol.ty else {
        return Value::Null;
    };
    let mut active = 0usize;
    let mut parens = 0usize;
    let mut brackets = 0usize;
    let mut braces = 0usize;
    for token in &tokens[open + 1..cursor] {
        match token.kind {
            TokenKind::LeftParen => parens += 1,
            TokenKind::RightParen => parens = parens.saturating_sub(1),
            TokenKind::LeftBracket => brackets += 1,
            TokenKind::RightBracket => brackets = brackets.saturating_sub(1),
            TokenKind::LeftBrace | TokenKind::HashLeftBrace => braces += 1,
            TokenKind::RightBrace => braces = braces.saturating_sub(1),
            TokenKind::Comma if parens == 0 && brackets == 0 && braces == 0 => active += 1,
            _ => {}
        }
    }
    if !parameters.is_empty() {
        active = active.min(parameters.len() - 1);
    }
    let labels: Vec<Value> = parameters
        .iter()
        .map(|(name, ty)| json!({ "label": format!("{name}: {ty}") }))
        .collect();
    json!({
        "signatures": [{
            "label": format!("fn {}{}", symbol.name, symbol.ty),
            "parameters": labels,
        }],
        "activeSignature": 0,
        "activeParameter": active,
    })
}
