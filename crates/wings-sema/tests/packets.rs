use wings_sema::analyze;

#[test]
fn byte_frames_require_a_byte_buffer() {
    let valid = analyze("actor P { on f -> int => match b\"a\" { <<byte>> => byte, _ => 0 } }");
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);
    let invalid = analyze("actor P { on f -> int => match 1 { <<byte>> => byte, _ => 0 } }");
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
