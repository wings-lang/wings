use wings_syntax::ast::{ExprKind, InterpolatedPart};
use wings_syntax::format::format_source;
use wings_syntax::parse_module;

fn parse_expr(expr: &str) -> Result<ExprKind, Vec<String>> {
    let source = format!("fn probe() -> int {{ let _ = {expr}\n 0 }}\n");
    let (parsed, _) = parse_module(&source);
    if !parsed.diagnostics.is_empty() {
        return Err(parsed
            .diagnostics
            .into_iter()
            .map(|d| format!("{}: {}", d.code, d.message))
            .collect());
    }
    let stmt = &parsed.program.functions[0].body.statements[0];
    let wings_syntax::ast::Statement::Let { value, .. } = stmt else {
        panic!("expected let statement");
    };
    Ok(value.kind.clone())
}

#[test]
fn format_source_handles_spacing_indentation_comments_crlf_and_idempotency() {
    assert_eq!(format_source("").unwrap(), "");
    assert_eq!(format_source("   \n\t\n").unwrap(), "");

    let messy = "struct Pair{a:int,b:int}\r\n\r\n\r\n// top comment\r\nactor Main{\r\nstate count:int=0\r\non step(x:int)->int{\r\nvar m=#{}\r\n'outer: while x>0{\r\nif x==1{break 'outer}\r\ncontinue 'outer\r\n}\r\nlet v=x|>double\r\nlet y:int?=null\r\nlet z=y??v\r\ncount+=z\r\ncount\r\n}\r\n}\r\nfn double(n:int)->int{n*2}\r\n";

    let first = format_source(messy).unwrap();
    // Formatting is strictly idempotent.
    let second = format_source(&first).unwrap();
    assert_eq!(first, second);

    // No CR characters remain; empty map stays `#{}`; spaced operators & labels formatted.
    assert!(!first.contains('\r'));
    assert!(first.contains("struct Pair { a: int, b: int }"));
    assert!(first.contains("var m = #{}"));
    assert!(first.contains("break 'outer"));
    assert!(first.contains("continue 'outer"));
    assert!(first.contains("x |> double"));
    assert!(first.contains("y ?? v"));
    assert!(first.contains("count += z"));
    assert!(first.contains("// top comment\n"));
    // Triple newline collapses to a single blank line.
    assert!(!first.contains("\n\n\n"));

    // Invalid syntax is refused cleanly.
    let err = format_source("fn broken( {").unwrap_err();
    assert!(err.contains("cannot format at byte"), "unexpected: {err}");
}

#[test]
fn string_and_raw_string_decoding_covers_escapes_and_errors() {
    // Plain escapes.
    let ExprKind::String(decoded) = parse_expr(r#""a\"b\\c\nd\re\tf\0g\$h\{i\}j""#).unwrap() else {
        panic!("expected string literal");
    };
    assert_eq!(decoded, "a\"b\\c\nd\re\tf\0g$h{i}j");

    // Raw strings preserve backslashes and quotes.
    let ExprKind::String(raw0) = parse_expr(r#"r"hello\nworld""#).unwrap() else {
        panic!("expected raw string");
    };
    assert_eq!(raw0, r"hello\nworld");

    let ExprKind::String(raw2) = parse_expr(r####"r##"say "hi" #end"##"####).unwrap() else {
        panic!("expected hashed raw string");
    };
    assert_eq!(raw2, r#"say "hi" #end"#);

    // Invalid escapes and raw control characters are rejected.
    for bad in [r#""bad \q escape""#, "\"raw\x07bell\"", "\"unterminated"] {
        assert!(parse_expr(bad).is_err(), "expected error for {bad:?}");
    }
}

#[test]
fn format_string_interpolation_nesting_and_error_cases() {
    // Escaped braces and nested quotes + nested f-string.
    let ExprKind::InterpolatedString(parts) =
        parse_expr(r#"f"{{prefix}} {1 + 2} {"lit"} {f"inner {3}"} }}""#).unwrap()
    else {
        panic!("expected interpolated string");
    };
    assert!(matches!(&parts[0], InterpolatedPart::Literal(s) if s == "{prefix} "));
    assert!(matches!(&parts[1], InterpolatedPart::Expr(_)));
    assert!(matches!(&parts[2], InterpolatedPart::Literal(s) if s == " "));
    assert!(matches!(&parts[3], InterpolatedPart::Expr(_)));
    assert!(matches!(&parts[4], InterpolatedPart::Literal(s) if s == " "));
    assert!(matches!(&parts[5], InterpolatedPart::Expr(_)));
    assert!(matches!(&parts[6], InterpolatedPart::Literal(s) if s == " }"));

    // Braces inside an interpolation expression (e.g. map literal).
    let ExprKind::InterpolatedString(map_parts) = parse_expr(r#"f"m={#{"k": 1}}""#).unwrap() else {
        panic!("expected interpolated string");
    };
    assert_eq!(map_parts.len(), 2);

    // F-string with only escaped braces becomes a plain string (no expr parts).
    let only_lit = parse_expr(r#"f"{{literal}}""#).unwrap();
    match only_lit {
        ExprKind::String(s) => assert_eq!(s, "{literal}"),
        ExprKind::InterpolatedString(parts) => {
            assert_eq!(parts.len(), 1);
            assert!(matches!(&parts[0], InterpolatedPart::Literal(s) if s == "{literal}"));
        }
        other => panic!("unexpected expr: {other:?}"),
    }

    // Error cases: empty hole, unmatched '}', unclosed '{', excessive nesting (> 64).
    for bad in [
        r#"f"empty {}""#,
        r#"f"blank {   }""#,
        r#"f"stray } brace""#,
        r#"f"unclosed {1 + 2""#,
    ] {
        assert!(
            parse_expr(bad).is_err(),
            "expected f-string error for {bad}"
        );
    }

    let deep = format!("f\"{}{}1{}\"", "{", "{ ".repeat(65), " }".repeat(66));
    assert!(parse_expr(&deep).is_err());
}

#[test]
fn byte_literal_decoding_covers_all_escapes_and_rejects_invalid_bytes() {
    let ExprKind::Bytes(bytes) = parse_expr(r#"b"AB\"\\\n\r\t\0\x00\x7f\xAb\xff""#).unwrap() else {
        panic!("expected bytes literal");
    };
    assert_eq!(
        bytes,
        vec![
            b'A', b'B', b'"', b'\\', b'\n', b'\r', b'\t', 0, 0x00, 0x7f, 0xab, 0xff
        ]
    );

    for bad in [
        r#"b"\q""#,
        r#"b"\x1""#,
        r#"b"\xzz""#,
        "b\"非ASCII\"",
        "b\"\x01\"",
    ] {
        assert!(parse_expr(bad).is_err(), "expected bytes error for {bad:?}");
    }
}
