use super::*;

// ---------------------------------------------------------------------------
// Handler signatures
// ---------------------------------------------------------------------------

#[test]
fn one_way_handlers_must_return_unit() {
    checked("actor P { state n = 0; on inc(v: int) { n += v } }");
    checked("actor P { on inc(v: int) {} }");
    checked("actor P { on inc(v: int) => () }");
    assert_error("actor P { on inc(v: int) { v } }", "T005", "expected ()");
    assert_error("actor P { on inc(v: int) => v }", "T005", "expected ()");
}

#[test]
fn reply_handlers_must_return_the_declared_type() {
    checked("actor P { on read -> int => 1 }");
    checked("actor P { on read -> int { 1 } }");
    checked("actor P { on read -> str => \"x\" }");
    checked("actor P { on read -> () {} }");
    assert_error("actor P { on read -> int => true }", "T005", "expected int");
    assert_error("actor P { on read -> int {} }", "T005", "expected int");
    assert_error(
        "actor P { on read -> bool => \"x\" }",
        "T005",
        "expected bool",
    );
    // unit reply handlers accept empty bodies
    assert_error("actor P { on read -> str {} }", "T005", "expected str");
}

#[test]
fn on_reply_signatures_are_strictly_validated() {
    // wrong parameter count
    assert_error(
        "actor P { on reply done(id: req, status: int) {} }",
        "T018",
        "'on reply' requires",
    );
    assert_error(
        "actor P { on reply done(id: req, status: int, value: int, extra: int) {} }",
        "T018",
        "'on reply' requires",
    );
    // wrong parameter types
    assert_error(
        "actor P { on reply done(id: int, status: int, value: int) {} }",
        "T018",
        "'on reply' requires",
    );
    assert_error(
        "actor P { on reply done(id: req, status: str, value: int) {} }",
        "T018",
        "'on reply' requires",
    );
    // on reply handlers cannot declare a reply type
    assert_error(
        "actor P { on reply done(id: req, res: Reply<int>) -> int => 1 }",
        "T018",
        "cannot return a reply value",
    );
    // valid variations of the payload type
    for payload in ["int", "bool", "()", "[int]", "bytes", "str", "pid"] {
        checked(&format!(
            "actor P {{ on reply done(id: req, res: Reply<{payload}>) {{}} }}"
        ));
    }
}

#[test]
fn handler_parameter_limits_are_enforced() {
    // 64 parameters are accepted
    let params = (0..64)
        .map(|i| format!("p{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    checked(&format!("actor P {{ on big({params}) {{}} }}"));
    // 65 parameters exceed the limit
    let params = (0..65)
        .map(|i| format!("p{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    assert_error(
        &format!("actor P {{ on big({params}) {{}} }}"),
        "T016",
        "exceeds 64 parameters",
    );
}

#[test]
fn message_struct_expansion_is_bounded() {
    // Inner has 8 int fields (10 nodes per use including the struct node); Outer
    // with 7 Inner fields expands to exactly 64 nodes, which is accepted
    let fields_inner = (0..8)
        .map(|i| format!("f{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    let inner = format!("struct Inner {{ {fields_inner} }}");
    let outer7 = format!(
        "struct Outer {{ {} }}",
        (0..7)
            .map(|i| format!("i{i}: Inner"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    let outer8 = format!(
        "struct Outer8 {{ {} }}",
        (0..8)
            .map(|i| format!("i{i}: Inner"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    checked(&format!(
        "{inner} {outer7} actor P {{ on take(v: Outer) {{}} }}"
    ));
    // adding one more int parameter pushes the cumulative expansion past 64
    assert_error(
        &format!("{inner} {outer7} actor P {{ on take(v: Outer, extra: int) {{}} }}"),
        "T016",
        "exceeds 64 total nodes",
    );
    // oversized struct reply types are rejected
    assert_error(
        &format!("{inner} {outer8} actor P {{ on read -> Outer8 {{ }} }}"),
        "T011",
        "struct reply expansion exceeds 64 total nodes",
    );
    // oversized struct completion payloads are rejected
    assert_error(
        &format!("{inner} {outer8} actor P {{ on reply done(id: req, v: Reply<Outer8>) {{}} }}"),
        "T011",
        "struct completion expansion exceeds 64 total nodes",
    );
}

// ---------------------------------------------------------------------------
// Effects restricted to handlers
// ---------------------------------------------------------------------------

#[test]
fn self_pid_is_only_available_in_handlers() {
    assert_error(
        "actor P { state me = self; on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn me() -> pid => self on ping {} }",
        "T018",
        "only supported in handlers",
    );
    checked("actor P { state n = 0; on ping -> pid => self }");
}

#[test]
fn spawn_send_ask_monitor_and_send_after_are_handler_only() {
    // state initializers cannot run effects
    assert_error(
        "actor P { state child: pid = spawn P(); on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { state x: () = self.send_after(10ms, ping); on ping {} }",
        "T018",
        "only supported in handlers",
    );
    // functions cannot run effects either
    assert_error(
        "actor P { fn f() { spawn P() } on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn f() { let id = self.ask(read, timeout: 1ms, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} on ping {} }",
        "T018",
        "only supported in handlers",
    );
    assert_error(
        "actor P { fn f() { self.monitor(on_down) } on down on_down(dead: pid, reason: ExitReason) {} on ping {} }",
        "T018",
        "only supported in handlers",
    );
    // positive: all effects inside a handler
    checked(
        r#"
        actor P {
          on start {
            let child = spawn P()
            child.tell(ping)
            self.send_after(10ms, ping)
            child.monitor(on_down)
            let id = self.ask(read, timeout: 100ms, then: done)
          }
          pub on ping {}
          on read -> int => 1
          on down on_down(dead: pid, reason: ExitReason) {}
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
    );
}

// ---------------------------------------------------------------------------
// Send / ask / send_after / monitor protocols
// ---------------------------------------------------------------------------

#[test]
fn send_after_validates_delay_and_handler_shape() {
    checked(
        r#"
        actor P {
          on start { self.send_after(10ms, tick(1)) }
          on tick(n: int) {}
        }
        "#,
    );
    assert_error(
        "actor P { on start { self.send_after(\"x\", tick) } on tick {} }",
        "T005",
        "expected duration",
    );
    // send_after cannot target a request/reply handler
    assert_error(
        "actor P { on start { self.send_after(10ms, read) } on read -> int => 1 }",
        "T018",
        "one-way",
    );
    // send_after cannot target reply completion handlers
    assert_error(
        "actor P { on start { self.send_after(10ms, done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "cannot be scheduled",
    );
    // arity mismatch
    assert_error(
        "actor P { on start { self.send_after(10ms, tick(1, 2)) } on tick(n: int) {} }",
        "T013",
        "expects 1 argument(s), found 2",
    );
    // unknown handler
    assert_error(
        "actor P { on start { self.send_after(10ms, missing) } }",
        "T018",
        "unknown message handler 'missing'",
    );
    // method form on a typed pid works
    checked(
        r#"
        actor W { pub on tick(n: int) {} }
        actor P {
          on start {
            let w = spawn W()
            w.send_after(5ms, tick(2))
          }
        }
        "#,
    );
}

#[test]
fn monitor_validates_target_and_handler_shape() {
    checked(
        r#"
        actor P {
          on start {
            let child = spawn P()
            child.monitor(on_down)
          }
          on down on_down(dead: pid, reason: ExitReason) {}
        }
        "#,
    );
    // target must be a pid
    assert_error(
        "actor P { on start { 1.monitor(on_down) } on down on_down(dead: pid, reason: ExitReason) {} }",
        "T005",
        "expected pid",
    );
    // handler must exist
    assert_error(
        "actor P { on start { self.monitor(missing) } }",
        "T018",
        "unknown monitor handler 'missing'",
    );
    // handler must be one-way with exactly two parameters
    assert_error(
        "actor P { on start { self.monitor(on_down) } on down on_down(dead: pid) {} }",
        "T018",
        "monitor handler must be",
    );
    assert_error(
        "actor P { on start { self.monitor(on_down) } on down on_down(dead: pid, reason: ExitReason) -> int => 1 }",
        "T018",
        "monitor handlers cannot return a reply value",
    );
    // reason parameter must be an ExitReason
    assert_error(
        "actor P { on start { self.monitor(on_down) } on down on_down(dead: pid, reason: str) {} }",
        "T005",
        "expected ExitReason",
    );
    // a reply completion handler cannot be a monitor target handler
    assert_error(
        "actor P { on start { self.monitor(done) } on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "monitor handler must be",
    );
}

#[test]
fn monitor_typed_targets_match_handler_first_parameter() {
    // typed pid target matches a typed handler parameter
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn W()
            w.monitor(on_down)
          }
          on down on_down(dead: pid<W>, reason: ExitReason) {}
        }
        "#,
    );
    // a differently-typed handler parameter is rejected
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          on start {
            let w = spawn W()
            w.monitor(on_down)
          }
          on down on_down(dead: pid<X>, reason: ExitReason) {}
        }
        "#,
        "T005",
        "expected pid<X>",
    );
}

#[test]
fn ask_validates_message_and_completion_shapes() {
    // unknown request message
    assert_error(
        "actor P { on start { let id = self.ask(missing, timeout: 10ms, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "unknown request message 'missing'",
    );
    // ask argument count and types are checked
    assert_error(
        "actor P { on start { let id = self.ask(read(1), timeout: 10ms, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<int>) {} }",
        "T013",
        "expects 0 argument(s), found 1",
    );
    // completion payload type must match the request reply type
    assert_error(
        "actor P { on start { let id = self.ask(read, timeout: 10ms, then: done) } on read -> int => 1 on reply done(id: req, res: Reply<str>) {} }",
        "T005",
        "expected str, found int",
    );
    checked(
        r#"
        actor P {
          on start {
            let id = self.ask(read, timeout: 10ms, then: done)
          }
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
    );
}

#[test]
fn ask_requires_reply_handlers_and_reply_completions() {
    // asking a one-way handler is rejected
    assert_error(
        "actor P { on start { let id = self.ask(cast_it, timeout: 10ms, then: done) } on cast_it {} on reply done(id: req, res: Reply<int>) {} }",
        "T018",
        "requires a handler that returns",
    );
    // the completion must itself be an 'on reply' handler
    assert_error(
        "actor P { on start { let id = self.ask(read, timeout: 10ms, then: read) } on read -> int => 1 }",
        "T018",
        "must be declared with 'on reply'",
    );
    // unknown completion handler
    assert_error(
        "actor P { on start { let id = self.ask(read, timeout: 10ms, then: missing) } on read -> int => 1 }",
        "T018",
        "unknown completion handler 'missing'",
    );
    // ask returns a req value
    checked(
        r#"
        actor P {
          state n = 0
          on start {
            let id = self.ask(read, timeout: 10ms, then: done)
            id.cancel()
          }
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
    );
}
