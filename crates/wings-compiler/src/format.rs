use std::fs;
use std::io::Write;
use std::path::Path;

use wings_sema::project::{Project, read_source_bounded};
use wings_syntax::{MAX_SOURCE_BYTES, TokenKind, lex, parse_module};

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

fn content<'source>(text: &'source str, token: &wings_syntax::Token) -> &'source str {
    let raw = &text[token.span.start..token.span.end];
    if token.kind == TokenKind::Comment {
        raw.strip_suffix('\r').unwrap_or(raw)
    } else {
        raw
    }
}

fn formatted(text: &str) -> Result<String, String> {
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

pub(super) fn file(input: &Path, check_only: bool) -> Result<(), String> {
    let (path, project) = Project::input(input, false)?;
    if project.is_remote(&path) || path.extension().is_none_or(|ext| ext != "wings") {
        return Err("expected a local .wings source".into());
    }
    let metadata = path.symlink_metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("expected a regular file, not a symlink".into());
    }
    let source = read_source_bounded(&path)?;
    let output = formatted(&source).map_err(|error| format!("{}: {error}", path.display()))?;
    if source == output {
        return Ok(());
    }
    if check_only {
        return Err(format!("{}: needs formatting", path.display()));
    }
    let mut staging = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
        .map_err(|error| error.to_string())?;
    staging
        .write_all(output.as_bytes())
        .map_err(|error| error.to_string())?;
    fs::set_permissions(staging.path(), metadata.permissions())
        .map_err(|error| error.to_string())?;
    if read_source_bounded(&path)? != source {
        return Err("source changed during formatting".into());
    }
    staging.persist(&path).map_err(|error| error.to_string())?;
    println!("formatted {}", path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_comments_and_literals_when_formatting_twice() {
        let input = "test  \"braces\"{\r\nlet  text=\"  {  }  \" // keep  spaces\r\n// {\r\ntext.len()==8\r\n}\r\n";
        let output = formatted(input).unwrap();
        assert_eq!(
            output,
            "test \"braces\" {\n  let text = \"  {  }  \" // keep  spaces\n  // {\n  text.len() == 8\n}\n"
        );
        assert_eq!(formatted(&output).unwrap(), output);
        assert!(formatted("actor Bad {").is_err());
    }
}
