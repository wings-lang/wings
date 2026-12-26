use serde_json::{Value, json};
use wings_sema::SymbolKind;
use wings_syntax::{KEYWORDS, TokenKind, lex};

use crate::workspace::Document;

/// Semantic token legend advertised during `initialize`, in index order.
pub(super) const TOKEN_TYPES: &[&str] = &[
    "type",
    "class",
    "enum",
    "enumMember",
    "struct",
    "function",
    "method",
    "property",
    "variable",
    "parameter",
    "keyword",
    "string",
    "number",
    "comment",
    "operator",
];

pub(super) const TOKEN_MODIFIERS: &[&str] = &["readonly"];

const TYPE: u32 = 0;
const CLASS: u32 = 1;
const ENUM: u32 = 2;
const ENUM_MEMBER: u32 = 3;
const STRUCT: u32 = 4;
const FUNCTION: u32 = 5;
const METHOD: u32 = 6;
const PROPERTY: u32 = 7;
const VARIABLE: u32 = 8;
const PARAMETER: u32 = 9;
const KEYWORD: u32 = 10;
const STRING: u32 = 11;
const NUMBER: u32 = 12;
const COMMENT: u32 = 13;

/// Returns LSP delta-encoded semantic tokens for the whole document.
pub(super) fn semantic_tokens(document: &Document) -> Value {
    let text = document.source.text();
    let (tokens, _) = lex(text);
    let mut data: Vec<u32> = Vec::new();
    let mut previous_line = 0u32;
    let mut previous_character = 0u32;
    for token in tokens {
        let Some((token_type, modifiers)) = classify(document, token.kind, token.span) else {
            continue;
        };
        let Some(slice) = text.get(token.span.start..token.span.end) else {
            continue;
        };
        let mut offset = 0usize;
        for piece in slice.split_inclusive('\n') {
            let segment = piece.strip_suffix('\n').unwrap_or(piece);
            let segment = segment.strip_suffix('\r').unwrap_or(segment);
            if !segment.is_empty()
                && let Some(position) = document.source.position(token.span.start + offset)
            {
                let Ok(length) = u32::try_from(segment.encode_utf16().count()) else {
                    continue;
                };
                if length == 0 {
                    continue;
                }
                let delta_line = position.line - previous_line;
                let delta_start = if delta_line == 0 {
                    position.character.saturating_sub(previous_character)
                } else {
                    position.character
                };
                data.extend_from_slice(&[delta_line, delta_start, length, token_type, modifiers]);
                previous_line = position.line;
                previous_character = position.character;
            }
            offset += piece.len();
        }
    }
    json!({ "data": data })
}

fn classify(document: &Document, kind: TokenKind, span: wings_source::Span) -> Option<(u32, u32)> {
    match kind {
        TokenKind::Whitespace | TokenKind::Eof | TokenKind::Invalid => None,
        TokenKind::Comment => Some((COMMENT, 0)),
        TokenKind::String | TokenKind::FormatString | TokenKind::Bytes => Some((STRING, 0)),
        TokenKind::Integer | TokenKind::Float => Some((NUMBER, 0)),
        TokenKind::Identifier => classify_identifier(document, span),
        TokenKind::Label => Some((KEYWORD, 0)),
        _ if KEYWORDS.iter().any(|(_, keyword)| *keyword == kind) => Some((KEYWORD, 0)),
        _ => None,
    }
}

fn classify_identifier(document: &Document, span: wings_source::Span) -> Option<(u32, u32)> {
    if let Some(symbol) = document.analysis.symbol_at(span.start) {
        if symbol.name.starts_with('$') || symbol.name.contains("$g") {
            return None;
        }
        let (token_type, modifiers) = match symbol.kind {
            SymbolKind::Actor => (CLASS, 0),
            SymbolKind::Service => (TYPE, 0),
            SymbolKind::Struct => (STRUCT, 0),
            SymbolKind::Enum => (ENUM, 0),
            SymbolKind::EnumVariant => (ENUM_MEMBER, 0),
            SymbolKind::TypeAlias => (TYPE, 0),
            SymbolKind::Const => (VARIABLE, 1),
            SymbolKind::Function => (FUNCTION, 0),
            SymbolKind::Handler => (METHOD, 0),
            SymbolKind::State => (PROPERTY, 0),
            SymbolKind::Parameter => (PARAMETER, 0),
            SymbolKind::Local => (VARIABLE, 0),
        };
        return Some((token_type, modifiers));
    }
    let text = document.source.text().get(span.start..span.end)?;
    let builtin_type = wings_sema::BUILTIN_TYPES
        .iter()
        .any(|(name, _)| *name == text)
        || matches!(text, "map" | "Reply" | "Result");
    builtin_type.then_some((TYPE, 0))
}
