use wings_source::{Diagnostic, MAX_DIAGNOSTICS, Span};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Identifier,
    Label,
    Integer,
    Float,
    String,
    FormatString,
    Bytes,
    Actor,
    Struct,
    Enum,
    Const,
    Type,
    Pub,
    Import,
    State,
    On,
    Fn,
    Let,
    Var,
    If,
    Else,
    While,
    For,
    In,
    Match,
    Return,
    Break,
    Continue,
    SelfKw,
    Spawn,
    Null,
    True,
    False,
    Colon,
    ColonColon,
    Dot,
    DotDot,
    DotDotEqual,
    Comma,
    Equal,
    EqualEqual,
    FatArrow,
    NotEqual,
    Bang,
    Question,
    QuestionQuestion,
    QuestionQuestionEqual,
    AndAnd,
    Ampersand,
    OrOr,
    Pipe,
    PipeGreater,
    Caret,
    Less,
    LessEqual,
    LessLess,
    Greater,
    GreaterEqual,
    GreaterGreater,
    HashLeftBrace,
    Arrow,
    Semicolon,
    LeftBrace,
    RightBrace,
    LeftParen,
    RightParen,
    LeftBracket,
    RightBracket,
    Plus,
    PlusEqual,
    Minus,
    MinusEqual,
    Star,
    StarEqual,
    Slash,
    SlashEqual,
    Percent,
    PercentEqual,
    Whitespace,
    Comment,
    Invalid,
    Eof,
}

impl TokenKind {
    pub fn is_trivia(self) -> bool {
        matches!(self, Self::Whitespace | Self::Comment)
    }
}

/// Keywords the lexer scans into dedicated token kinds, paired with their
/// `TokenKind` so the lexer and tooling share one table.
pub const KEYWORDS: &[(&str, TokenKind)] = &[
    ("actor", TokenKind::Actor),
    ("struct", TokenKind::Struct),
    ("enum", TokenKind::Enum),
    ("const", TokenKind::Const),
    ("type", TokenKind::Type),
    ("pub", TokenKind::Pub),
    ("import", TokenKind::Import),
    ("state", TokenKind::State),
    ("on", TokenKind::On),
    ("fn", TokenKind::Fn),
    ("let", TokenKind::Let),
    ("var", TokenKind::Var),
    ("if", TokenKind::If),
    ("else", TokenKind::Else),
    ("while", TokenKind::While),
    ("for", TokenKind::For),
    ("in", TokenKind::In),
    ("match", TokenKind::Match),
    ("return", TokenKind::Return),
    ("break", TokenKind::Break),
    ("continue", TokenKind::Continue),
    ("self", TokenKind::SelfKw),
    ("spawn", TokenKind::Spawn),
    ("null", TokenKind::Null),
    ("true", TokenKind::True),
    ("false", TokenKind::False),
];

/// Contextual modifier in `on reply <name>`; otherwise an identifier.
pub const REPLY_MODIFIER: &str = "reply";

/// Contextual modifier in `on down <name>`; otherwise an identifier.
pub const DOWN_MODIFIER: &str = "down";

/// Contextual top-level item keyword `supervisor <Name> { ... }`; otherwise an identifier.
pub const SUPERVISOR_MODIFIER: &str = "supervisor";

/// Whether `name` scans as one identifier token under the lexer's Unicode
/// rules and is not a hard keyword.
pub fn is_valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if first != '_' && !first.is_alphabetic() {
        return false;
    }
    if !chars.all(|ch| ch == '_' || ch.is_alphanumeric()) {
        return false;
    }
    keyword_kind(name) == TokenKind::Identifier
}

fn keyword_kind(text: &str) -> TokenKind {
    KEYWORDS
        .iter()
        .find_map(|&(word, kind)| (word == text).then_some(kind))
        .unwrap_or(TokenKind::Identifier)
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokenKind,
    pub span: Span,
}

fn scan_string_body(text: &str, mut offset: usize, is_fstring: bool) -> (usize, bool) {
    let bytes = text.as_bytes();
    let mut escaped = false;
    while let Some(next) = text[offset..].chars().next() {
        if matches!(next, '\n' | '\r') {
            return (offset, false);
        }
        let step = next.len_utf8();
        if escaped {
            escaped = false;
            offset += step;
            continue;
        }
        if next == '\\' {
            escaped = true;
            offset += step;
            continue;
        }
        if next == '"' {
            return (offset + step, true);
        }
        if is_fstring && next == '{' {
            if bytes.get(offset + 1) == Some(&b'{') {
                offset += 2;
                continue;
            }
            let Some(close_brace) = crate::string::scan_brace_expr(text, offset + 1, true) else {
                // Advance to line end so the unterminated f-string span covers the rest of the line.
                let tail = text[offset..]
                    .find(['\n', '\r'])
                    .map_or(text.len(), |rel| offset + rel);
                return (tail, false);
            };
            offset = close_brace + 1;
            continue;
        }
        offset += step;
    }
    (offset, false)
}

pub fn lex(text: &str) -> (Vec<Token>, Vec<Diagnostic>) {
    let mut tokens = Vec::new();
    let mut diagnostics = Vec::new();
    let mut offset = 0;
    let bytes = text.as_bytes();
    while let Some(character) = text[offset..].chars().next() {
        let start = offset;
        offset += character.len_utf8();
        let kind = if character.is_whitespace() {
            while let Some(next) = text[offset..].chars().next() {
                if !next.is_whitespace() {
                    break;
                }
                offset += next.len_utf8();
            }
            TokenKind::Whitespace
        } else if character == 'r' && text[offset..].trim_start_matches('#').starts_with('"') {
            let hashes = bytes[offset..]
                .iter()
                .take_while(|&&byte| byte == b'#')
                .count();
            offset += hashes + 1;
            let end = text[offset..].match_indices('"').find_map(|(index, _)| {
                let end = offset + index + 1;
                (bytes.get(end..end + hashes) == Some(&bytes[start + 1..start + 1 + hashes]))
                    .then_some(end + hashes)
            });
            offset = end.unwrap_or(text.len());
            if end.is_none() && diagnostics.len() < MAX_DIAGNOSTICS {
                diagnostics.push(Diagnostic::error(
                    "S005",
                    "unterminated raw string literal",
                    Span::new(start, offset),
                ));
            }
            TokenKind::String
        } else if character == '"' {
            let (end, closed) = scan_string_body(text, offset, false);
            offset = end;
            if !closed && diagnostics.len() < MAX_DIAGNOSTICS {
                diagnostics.push(Diagnostic::error(
                    "S005",
                    "unterminated string literal",
                    Span::new(start, offset),
                ));
            }
            TokenKind::String
        } else if (character == 'b' || character == 'f') && bytes.get(offset) == Some(&b'"') {
            offset += 1;
            let is_fstring = character == 'f';
            let (end, closed) = scan_string_body(text, offset, is_fstring);
            offset = end;
            if !closed && diagnostics.len() < MAX_DIAGNOSTICS {
                diagnostics.push(Diagnostic::error(
                    "S005",
                    if is_fstring {
                        "unterminated format string literal"
                    } else {
                        "unterminated byte literal"
                    },
                    Span::new(start, offset),
                ));
            }
            if is_fstring {
                TokenKind::FormatString
            } else {
                TokenKind::Bytes
            }
        } else if character == '/' && bytes.get(offset) == Some(&b'/') {
            while let Some(next) = text[offset..].chars().next() {
                if next == '\n' {
                    break;
                }
                offset += next.len_utf8();
            }
            TokenKind::Comment
        } else if character.is_ascii_digit() {
            while let Some(&byte) = bytes.get(offset) {
                if byte.is_ascii_digit() {
                    offset += 1;
                } else if byte == b'_' && bytes.get(offset + 1).is_some_and(u8::is_ascii_digit) {
                    offset += 2;
                } else {
                    break;
                }
            }
            // Float literal: a fraction requires digits after the dot so
            // method calls (`1.at(0)`) and ranges (`1..5`) stay integers, and
            // an exponent requires digits after `e`/`E` (with an optional
            // sign) so `1e` or `1send` never become floats.
            let mut is_float = false;
            if bytes.get(offset) == Some(&b'.')
                && bytes.get(offset + 1).is_some_and(u8::is_ascii_digit)
            {
                is_float = true;
                offset += 2;
                while let Some(&byte) = bytes.get(offset) {
                    if byte.is_ascii_digit() {
                        offset += 1;
                    } else if byte == b'_' && bytes.get(offset + 1).is_some_and(u8::is_ascii_digit)
                    {
                        offset += 2;
                    } else {
                        break;
                    }
                }
            }
            if matches!(bytes.get(offset), Some(b'e' | b'E')) {
                let mut scan = offset + 1;
                if matches!(bytes.get(scan), Some(b'+' | b'-')) {
                    scan += 1;
                }
                if bytes.get(scan).is_some_and(u8::is_ascii_digit) {
                    is_float = true;
                    offset = scan + 1;
                    while let Some(&byte) = bytes.get(offset) {
                        if byte.is_ascii_digit() {
                            offset += 1;
                        } else if byte == b'_'
                            && bytes.get(offset + 1).is_some_and(u8::is_ascii_digit)
                        {
                            offset += 2;
                        } else {
                            break;
                        }
                    }
                }
            }
            if is_float {
                TokenKind::Float
            } else {
                // Duration (`ms`, `s`, `m`, `h`) and capacity (`KiB`, `MiB`) literal suffixes
                // (when not followed by an identifier character).
                let suffix_len = if matches!(bytes.get(offset..offset + 3), Some(b"KiB" | b"MiB")) {
                    3
                } else if bytes.get(offset..offset + 2) == Some(b"ms") {
                    2
                } else if matches!(bytes.get(offset), Some(b's' | b'm' | b'h')) {
                    1
                } else {
                    0
                };
                if suffix_len > 0 {
                    let after = offset + suffix_len;
                    let continues_ident = text[after..]
                        .chars()
                        .next()
                        .is_some_and(|ch| ch == '_' || ch.is_alphanumeric());
                    if !continues_ident {
                        offset = after;
                    }
                }
                TokenKind::Integer
            }
        } else if character == '_' || character.is_alphabetic() {
            while let Some(next) = text[offset..].chars().next() {
                if next != '_' && !next.is_alphanumeric() {
                    break;
                }
                offset += next.len_utf8();
            }
            keyword_kind(&text[start..offset])
        } else {
            match character {
                ':' if bytes.get(offset) == Some(&b':') => {
                    offset += 1;
                    TokenKind::ColonColon
                }
                ':' => TokenKind::Colon,
                '.' if bytes.get(offset) == Some(&b'.') && bytes.get(offset + 1) == Some(&b'=') => {
                    offset += 2;
                    TokenKind::DotDotEqual
                }
                '.' if bytes.get(offset) == Some(&b'.') => {
                    offset += 1;
                    TokenKind::DotDot
                }
                '.' => TokenKind::Dot,
                ',' => TokenKind::Comma,
                '=' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::EqualEqual
                }
                '=' if bytes.get(offset) == Some(&b'>') => {
                    offset += 1;
                    TokenKind::FatArrow
                }
                '=' => TokenKind::Equal,
                '!' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::NotEqual
                }
                '!' => TokenKind::Bang,
                '?' if bytes.get(offset) == Some(&b'?') && bytes.get(offset + 1) == Some(&b'=') => {
                    offset += 2;
                    TokenKind::QuestionQuestionEqual
                }
                '?' if bytes.get(offset) == Some(&b'?') => {
                    offset += 1;
                    TokenKind::QuestionQuestion
                }
                '?' => TokenKind::Question,
                '&' if bytes.get(offset) == Some(&b'&') => {
                    offset += 1;
                    TokenKind::AndAnd
                }
                '&' => TokenKind::Ampersand,
                '^' => TokenKind::Caret,
                '#' if bytes.get(offset) == Some(&b'{') => {
                    offset += 1;
                    TokenKind::HashLeftBrace
                }
                '|' if bytes.get(offset) == Some(&b'|') => {
                    offset += 1;
                    TokenKind::OrOr
                }
                '|' if bytes.get(offset) == Some(&b'>') => {
                    offset += 1;
                    TokenKind::PipeGreater
                }
                '|' => TokenKind::Pipe,
                '<' if bytes.get(offset) == Some(&b'<') => {
                    offset += 1;
                    TokenKind::LessLess
                }
                '<' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::LessEqual
                }
                '>' if bytes.get(offset) == Some(&b'>') => {
                    offset += 1;
                    TokenKind::GreaterGreater
                }
                '>' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::GreaterEqual
                }
                '<' => TokenKind::Less,
                '>' => TokenKind::Greater,
                ';' => TokenKind::Semicolon,
                '{' => TokenKind::LeftBrace,
                '}' => TokenKind::RightBrace,
                '(' => TokenKind::LeftParen,
                ')' => TokenKind::RightParen,
                '[' => TokenKind::LeftBracket,
                ']' => TokenKind::RightBracket,
                '+' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::PlusEqual
                }
                '+' => TokenKind::Plus,
                '-' if bytes.get(offset) == Some(&b'>') => {
                    offset += 1;
                    TokenKind::Arrow
                }
                '-' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::MinusEqual
                }
                '-' => TokenKind::Minus,
                '*' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::StarEqual
                }
                '*' => TokenKind::Star,
                '/' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::SlashEqual
                }
                '/' => TokenKind::Slash,
                '%' if bytes.get(offset) == Some(&b'=') => {
                    offset += 1;
                    TokenKind::PercentEqual
                }
                '%' => TokenKind::Percent,
                '\'' if text[offset..]
                    .chars()
                    .next()
                    .is_some_and(|next| next == '_' || next.is_alphabetic()) =>
                {
                    while let Some(next) = text[offset..].chars().next() {
                        if next != '_' && !next.is_alphanumeric() {
                            break;
                        }
                        offset += next.len_utf8();
                    }
                    TokenKind::Label
                }
                _ => {
                    if diagnostics.len() < MAX_DIAGNOSTICS {
                        diagnostics.push(Diagnostic::error(
                            "S001",
                            format!("unexpected character {character:?}"),
                            Span::new(start, offset),
                        ));
                    }
                    TokenKind::Invalid
                }
            }
        };
        tokens.push(Token {
            kind,
            span: Span::new(start, offset),
        });
    }
    tokens.push(Token {
        kind: TokenKind::Eof,
        span: Span::new(text.len(), text.len()),
    });
    (tokens, diagnostics)
}
