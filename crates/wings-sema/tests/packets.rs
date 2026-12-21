use wings_sema::analyze;

#[test]
fn byte_frames_require_a_byte_buffer() {
    let valid = analyze("actor P { on f -> int => match b\"a\" { <<byte:u8>> => byte, _ => 0 } }");
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);
    let invalid = analyze("actor P { on f -> int => match 1 { <<byte:u8>> => byte, _ => 0 } }");
    assert!(
        invalid
            .diagnostics
            .iter()
            .any(|error| error.code == "T005" && error.message.contains("bytes"))
    );
}

#[test]
fn packet_and_tuple_errors_are_reported_before_lowering() {
    for (body, code, message) in [
        (
            "json => json { value: 1, value: 2 }",
            "T004",
            "duplicate JSON field",
        ),
        ("bytes => <<42:bytes>>", "T005", "expected bytes"),
        ("bytes => <<256:u8>>", "T023", "out of range for u8"),
        ("bytes => <<-1:u8>>", "T023", "out of range for u8"),
        ("bytes => <<65536:u16be>>", "T023", "out of range for u16be"),
        ("bytes => <<-1:u16le>>", "T023", "out of range for u16le"),
        (
            "bytes => <<4294967296:u32be>>",
            "T023",
            "out of range for u32be",
        ),
        ("bytes => <<-1:u32le>>", "T023", "out of range for u32le"),
        ("bytes => <<1:u32>>", "T005", "expected u8"),
        (
            "int { let (first, second) = (1, 2, 3); first }",
            "T019",
            "arity",
        ),
    ] {
        let result = analyze(&format!("actor P {{ on f -> {body} }}"));
        assert!(
            result
                .diagnostics
                .iter()
                .any(|error| error.code == code && error.message.contains(message)),
            "{body}: {:?}",
            result.diagnostics
        );
    }
}

#[test]
fn byte_pattern_sized_bytes_const_and_forward_ref_checks() {
    let ok = analyze(
        r#"
        const HEADER = 4
        actor P {
          on f(buf: bytes) -> int {
            match buf {
              <<b"WG", len:u16be, body:bytes(len), rest:bytes>> => body.len() + rest.len()
              <<hdr:bytes(HEADER), _:bytes>> => hdr.len()
              _ => -1
            }
          }
        }
        "#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    let neg_lit = analyze(
        "actor P { on f(buf: bytes) -> int => match buf { <<body:bytes(-1)>> => body.len(), _ => 0 } }",
    );
    assert!(
        neg_lit
            .diagnostics
            .iter()
            .any(|d| d.code == "T023" && d.message.contains("non-negative")),
        "{:?}",
        neg_lit.diagnostics
    );

    let neg_const = analyze(
        "const NEG = -2
         actor P { on f(buf: bytes) -> int => match buf { <<body:bytes(NEG)>> => body.len(), _ => 0 } }",
    );
    assert!(
        neg_const
            .diagnostics
            .iter()
            .any(|d| d.code == "T023" && d.message.contains("non-negative")),
        "{:?}",
        neg_const.diagnostics
    );

    let forward_ref = analyze(
        "actor P { on f(buf: bytes) -> int => match buf { <<body:bytes(len), len:u8>> => body.len(), _ => 0 } }",
    );
    assert!(
        forward_ref
            .diagnostics
            .iter()
            .any(|d| d.code == "T005" && d.message.contains("bound earlier")),
        "{:?}",
        forward_ref.diagnostics
    );

    let out_of_range_const = analyze(
        "const BIG = 70000
         actor P { on f -> bytes => <<BIG:u16be>> }",
    );
    assert!(
        out_of_range_const
            .diagnostics
            .iter()
            .any(|d| d.code == "T023" && d.message.contains("out of range for u16be")),
        "{:?}",
        out_of_range_const.diagnostics
    );
}
