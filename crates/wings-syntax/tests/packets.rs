use wings_syntax::parse;

#[test]
fn raw_strings_and_optional_access() {
    let parsed = parse(r###"actor P { on text -> str => r##"a\n"#b"## }"###);
    assert!(parsed.diagnostics.is_empty());
    assert!(
        matches!(&parsed.program.actors[0].handlers[0].body.tail.as_ref().unwrap().kind,wings_syntax::ast::ExprKind::String(value) if value == "a\\n\"#b")
    );
    assert!(
        !parse("actor P { on read -> str => r#\"oops\" }")
            .diagnostics
            .is_empty()
    );
    assert!(
        parse("actor P { on read -> int => user?.name?.len() ?? 0 }")
            .diagnostics
            .is_empty()
    );
}

#[test]
fn reject_invalid_byte_patterns() {
    for pattern in ["<<256>>", "<<rest:bytes, 0>>", "<<id:u32>>", "<<id"] {
        let source =
            format!("actor P {{ on read -> int => match b\"\" {{ {pattern} => 1, _ => 0 }} }}");
        assert!(!parse(&source).diagnostics.is_empty(), "{pattern}");
    }
}
