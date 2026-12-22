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
fn reject_invalid_byte_patterns_and_pack_segments() {
    for pattern in [
        "<<256:u8>>",
        "<<-1:u8>>",
        "<<65536:u16be>>",
        "<<-1:u16le>>",
        "<<4294967296:u32be>>",
        "<<rest:bytes, 0:u8>>",
        "<<id:u32>>",
        "<<id:32/big>>",
        "<<id>>",
        "<<4>>",
        "<<_>>",
        "<<b\"WG\":bytes>>",
        "<<id",
    ] {
        let source =
            format!("actor P {{ on read -> int => match b\"\" {{ {pattern} => 1, _ => 0 }} }}");
        assert!(!parse(&source).diagnostics.is_empty(), "{pattern}");
    }

    for expr in [
        "<<4>>",
        "<<kind>>",
        "<<b\"WG\":bytes>>",
        "<<body:bytes(4)>>",
    ] {
        let source = format!("actor P {{ on f(kind: int, body: bytes) -> bytes => {expr} }}");
        assert!(!parse(&source).diagnostics.is_empty(), "{expr}");
    }
}

#[test]
fn accept_p0_byte_frames_and_patterns() {
    let source = r#"
    const HEADER = 4
    actor P {
      on encode(kind: int, len: int, body: bytes) -> bytes {
        <<b"WG", 4:u8, kind:u8, len:u16be, len:u16le, len:u32be, len:u32le, len:i64be, body:bytes>>
      }
      on decode(buf: bytes) -> int {
        match buf {
          <<b"GET /events ", rest:bytes>> => rest.len()
          <<b"WG">> => 0
          <<len:u32be, kind:u8, body:bytes(len), rest:bytes>> => kind + body.len() + rest.len()
          <<_:u8, body:bytes(HEADER), _:bytes>> => body.len()
          <<4:u8, a:u16be, b:u16le, c:u32le, d:i64be>> => a + b + c + d
          _ => -1
        }
      }
    }
    "#;
    let parsed = parse(source);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
}
