use wings_syntax::TokenKind;

pub(super) fn hover_error_operator(text: &str, offset: usize) -> Option<String> {
    let (tokens, _) = wings_syntax::lex(text);
    let non_trivia: Vec<_> = tokens.iter().filter(|tok| !tok.kind.is_trivia()).collect();
    let idx = non_trivia
        .iter()
        .position(|tok| tok.span.contains(offset))?;
    let tok = non_trivia[idx];
    match tok.kind {
        TokenKind::Question => {
            let next_is_dot = non_trivia
                .get(idx + 1)
                .is_some_and(|next| next.kind == TokenKind::Dot);
            if next_is_dot {
                return None;
            }
            Some(
                "? (error propagation): unwraps T? or Result<T, E>; on null/Err it returns normally and commits candidate actor state (unlike fail(), which faults and rolls back state). Already-dispatched effects remain."
                    .to_string(),
            )
        }
        TokenKind::Identifier if &text[tok.span.start..tok.span.end] == "fail" => Some(
            "fail([str]) -> !: raises a managed actor fault and rolls back uncommitted candidate state (unlike ?, which returns normally and commits state). Already-dispatched effects are not undone."
                .to_string(),
        ),
        _ => None,
    }
}

pub(super) fn expects_reply_modifier(prefix: &str) -> bool {
    use wings_syntax::REPLY_MODIFIER;

    let word = prefix
        .rsplit(|ch: char| ch != '_' && !ch.is_alphanumeric())
        .next()
        .unwrap_or("");
    if !REPLY_MODIFIER.starts_with(word) {
        return false;
    }
    let (tokens, _) = wings_syntax::lex(prefix);
    let mut tokens = tokens
        .iter()
        .rev()
        .skip(1)
        .skip_while(|token| token.kind == TokenKind::Whitespace);
    if !word.is_empty()
        && !tokens
            .next()
            .is_some_and(|token| token.kind == TokenKind::Identifier)
    {
        return false;
    }
    tokens
        .find(|token| !token.kind.is_trivia())
        .is_some_and(|token| token.kind == TokenKind::On)
}
