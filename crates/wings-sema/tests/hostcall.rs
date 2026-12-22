use wings_sema::{Analysis, analyze};

fn checked(text: &str) -> Analysis {
    let analysis = analyze(text);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    analysis
}

fn assert_error(text: &str, code: &str, fragment: &str) {
    let analysis = analyze(text);
    let diagnostic = analysis
        .diagnostics
        .iter()
        .find(|d| d.code == code && d.message.contains(fragment));
    assert!(
        diagnostic.is_some(),
        "expected {code} containing {fragment:?}, got {:?}",
        analysis.diagnostics
    );
}

#[test]
fn cancel_and_hostcall_are_handler_only() {
    assert_error(
        "actor P { fn f(id: req) { id.cancel() } on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn f() -> bytes => hostcall(\"net\", b\"\", 10ms) on ping {} }",
        "T018",
        "only supported in handlers",
    );
}

#[test]
fn hostcall_validates_argument_types_and_arity() {
    checked(r#"actor P { on ping -> bytes => hostcall("cap", b"data", 100ms) }"#);
    assert_error(
        r#"actor P { on ping { let x = hostcall("cap") } }"#,
        "T013",
        "hostcall expects 3 argument",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall(1, b"", 10ms) } }"#,
        "T005",
        "expected str",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall("cap", "not-bytes", 10ms) } }"#,
        "T005",
        "expected bytes",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall("cap", b"", true) } }"#,
        "T005",
        "expected duration",
    );
}

#[test]
fn hostcall_async_validates_arguments_and_completion_handler() {
    checked(
        r#"
        actor P {
          state pending: req? = null
          on fire {
            pending = hostcall_async("io.echo", b"data", 1s, then: io_done)
          }
          on reply io_done(id: req, res: Reply<bytes>) {}
        }
        "#,
    );
    assert_error(
        "actor P { fn f() -> req => hostcall_async(\"cap\", b\"\", 10ms, then: io_done) on ping {} on reply io_done(id: req, res: Reply<bytes>) {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async(1, b"", 10ms, then: io_done) } on reply io_done(id: req, res: Reply<bytes>) {} }"#,
        "T005",
        "expected str",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", "not-bytes", 10ms, then: io_done) } on reply io_done(id: req, res: Reply<bytes>) {} }"#,
        "T005",
        "expected bytes",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", true, then: io_done) } on reply io_done(id: req, res: Reply<bytes>) {} }"#,
        "T005",
        "expected duration",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", 10ms, then: missing) } }"#,
        "T018",
        "unknown completion handler 'missing'",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", 10ms, then: plain) } on plain {} }"#,
        "T018",
        "must be declared with 'on reply'",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", 10ms, then: io_done) } on reply io_done(id: req, res: Reply<int>) {} }"#,
        "T005",
        "expected Reply<bytes>",
    );
    checked(
        r#"
        actor P {
          state pending: req? = null
          on fire(conn: int, label: str) {
            pending = hostcall_async("io.echo", b"data", 1s, then: io_done(conn, label))
          }
          on reply io_done(id: req, conn: int, label: str, res: Reply<bytes>) {}
        }
        "#,
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", 10ms, then: io_done) } on reply io_done(id: req, tag: int, res: Reply<bytes>) {} }"#,
        "T013",
        "expects 1 context argument",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", 10ms, then: io_done("wrong")) } on reply io_done(id: req, tag: int, res: Reply<bytes>) {} }"#,
        "T005",
        "expected int",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", 10ms, then: io_done(1)) } on reply io_done(id: req, res: Reply<bytes>) {} }"#,
        "T013",
        "expects 0 context argument",
    );
    assert_error(
        r#"actor P { on ping { let x = hostcall_async("cap", b"", 10ms, then: io_done) } on reply io_done(id: int, res: Reply<bytes>) {} }"#,
        "T005",
        "must be 'req'",
    );
}
