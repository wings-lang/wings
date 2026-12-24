use crate::{MAX_SOURCE_BYTES, TokenKind, lex, parse_module};

fn space(left: TokenKind, right: TokenKind, separated: bool) -> bool {
    use TokenKind::*;
    if left == Comment || right == Comment {
        return true;
    }
    if matches!(
        right,
        Comma | Semicolon | Colon | RightParen | RightBracket | Dot | ColonColon
    ) || matches!(left, LeftParen | LeftBracket | Dot | ColonColon)
        || (matches!(left, LeftBrace | HashLeftBrace) && right == RightBrace)
    {
        return false;
    }
    let spaced = |kind| {
        matches!(
            kind,
            Equal
                | EqualEqual
                | NotEqual
                | FatArrow
                | Arrow
                | Plus
                | Star
                | Slash
                | Percent
                | PlusEqual
                | MinusEqual
                | StarEqual
                | SlashEqual
                | PercentEqual
                | AndAnd
                | OrOr
                | PipeGreater
                | QuestionQuestion
                | QuestionQuestionEqual
        )
    };
    spaced(left)
        || spaced(right)
        || matches!(
            left,
            Comma | Colon | Semicolon | LeftBrace | HashLeftBrace | RightBrace
        )
        || matches!(right, LeftBrace | RightBrace)
        || (matches!(left, Break | Continue) && right == Label)
        || separated
}

fn check(text: &str) -> Result<(), String> {
    if let Some(error) = parse_module(text).0.diagnostics.first() {
        return Err(format!(
            "cannot format at byte {}: {}",
            error.span.start, error.message
        ));
    }
    Ok(())
}

fn content<'source>(text: &'source str, token: &crate::Token) -> &'source str {
    let raw = &text[token.span.start..token.span.end];
    if token.kind == TokenKind::Comment {
        raw.strip_suffix('\r').unwrap_or(raw)
    } else {
        raw
    }
}

pub fn format_source(text: &str) -> Result<String, String> {
    use TokenKind::*;
    check(text)?;
    let (tokens, _) = lex(text);
    let mut output = std::string::String::new();
    let mut depth = 0usize;
    let mut previous = None;
    let mut end = 0;
    for token in tokens
        .iter()
        .filter(|token| !matches!(token.kind, Whitespace | Eof))
    {
        let kind = token.kind;
        let gap = &text[end..token.span.start];
        if matches!(kind, RightBrace | RightParen | RightBracket) {
            depth = depth.saturating_sub(1);
        }
        if let Some(left) = previous {
            let lines = gap.bytes().filter(|byte| *byte == b'\n').count();
            if lines != 0 || gap.contains('\r') {
                output.push_str(if lines > 1 { "\n\n" } else { "\n" });
                output.push_str(&"  ".repeat(depth));
            } else if space(left, kind, !gap.is_empty()) {
                output.push(' ');
            }
        }
        output.push_str(content(text, token));
        if output.len() >= MAX_SOURCE_BYTES {
            return Err("formatted source exceeds 1 MiB".into());
        }
        if matches!(kind, LeftBrace | HashLeftBrace | LeftParen | LeftBracket) {
            depth += 1;
        }
        end = token.span.end;
        previous = Some(kind);
    }
    if !output.is_empty() {
        output.push('\n');
    }
    check(&output)?;
    let (after, _) = lex(&output);
    let original = tokens
        .iter()
        .filter(|token| token.kind != Whitespace)
        .map(|token| (token.kind, content(text, token)));
    let current = after
        .iter()
        .filter(|token| token.kind != Whitespace)
        .map(|token| (token.kind, content(&output, token)));
    if !original.eq(current) {
        return Err("refusing to change source tokens".into());
    }
    Ok(output)
}
