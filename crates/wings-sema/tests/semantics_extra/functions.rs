use super::*;

// ---------------------------------------------------------------------------
// Functions
// ---------------------------------------------------------------------------

#[test]
fn functions_validate_return_types_and_arguments() {
    checked(
        r#"
        actor P {
          fn add(a: int, b: int) -> int => a + b
          fn nop() {}
          on run -> int {
            nop()
            add(1, 2)
          }
        }
        "#,
    );
    assert_error(
        "actor P { fn f() -> int => true on ping {} }",
        "T005",
        "expected int",
    );
    assert_error(
        "actor P { fn f(a: int) -> int => a on ping { let x = f() } }",
        "T013",
        "expects 1 argument(s), found 0",
    );
    assert_error(
        "actor P { fn f(a: int) -> int => a on ping { let x = f(1, 2) } }",
        "T013",
        "expects 1 argument(s), found 2",
    );
    assert_error(
        "actor P { fn f(a: int) -> int => a on ping { let x = f(\"s\") } }",
        "T005",
        "expected int",
    );
    // functions without a declared return type return unit
    assert_error("actor P { fn f() { 1 } on ping {} }", "T005", "expected ()");
    checked("actor P { fn f() { let x = 1 } on ping { f() } }");
}

#[test]
fn function_names_cannot_be_reserved_or_duplicated() {
    // reserved names that parse as identifiers are rejected by the checker
    for reserved in ["gc", "fail", "send_after", "hostcall"] {
        assert_error(
            &format!("actor P {{ fn {reserved}() {{}} on ping {{}} }}"),
            "T004",
            "duplicate or reserved function name",
        );
    }
    assert_error(
        "actor P { fn f() {} fn f() {} on ping {} }",
        "T004",
        "duplicate or reserved function name 'f'",
    );
    assert_error(
        "actor P { fn myFunc() {} on ping {} }",
        "T020",
        "snake_case",
    );
}

#[test]
fn builtin_and_contextual_names_only_apply_in_their_own_positions() {
    checked(
        r#"
        actor P {
          state int = 1
          state fail = 2
          state reply = 3
          fn bool(value: int) -> bool => value == 1
          fn monitor() -> int => 4
          on reply -> int => reply + monitor()
          on test -> int {
            let gc = 2
            gc();
            if bool(int) { fail + gc } else { fail("test"); 0 }
          }
          on request(timeout: duration, then: duration) {
            self.ask(reply, timeout: timeout + then, then: done);
          }
          on reply done(_: req, _: Reply<int>) {}
        }
        "#,
    );
}

#[test]
fn unknown_and_non_callable_callees_are_rejected() {
    assert_error(
        &handler("missing_fn(1)"),
        "T012",
        "unknown function 'missing_fn'",
    );
    // locals are not callable
    assert_error(&handler("let f = 1; f(2)"), "T012", "not callable");
    // states are not callable
    assert_error(
        "actor P { state f = 1; on ping { let x = f(2) } }",
        "T012",
        "not callable",
    );
    // parameters are not callable
    assert_error(
        "actor P { on ping(f: int) { let x = f(2) } }",
        "T012",
        "not callable",
    );
}

#[test]
fn functions_cannot_access_state_or_effects_but_can_call_functions() {
    // state bindings are not in scope inside fn bodies
    assert_error(
        "actor P { state n = 0; fn f() -> int => n on ping {} }",
        "T006",
        "unknown name 'n'",
    );
    // sibling fn calls are fine, including forward references
    checked(
        r#"
        actor P {
          fn forward(x: int) -> int => helper(x) + 1
          fn helper(x: int) -> int => x * 2
          on run -> int => forward(3)
        }
        "#,
    );
    // gc() is allowed inside fn bodies
    checked("actor P { fn f() { gc() } on ping { f() } }");
    // gc takes no arguments
    assert_error(&handler("gc(1); value"), "T013", "gc() takes no arguments");
}

#[test]
fn deep_function_call_chains_are_bounded() {
    // a chain of 32 nested calls is accepted
    let depth_ok = {
        let mut src = String::from("actor P {\n");
        for i in 0..32 {
            if i == 31 {
                src.push_str(&format!("fn f{i}() -> int => 0\n"));
            } else {
                src.push_str(&format!("fn f{i}() -> int => f{}()\n", i + 1));
            }
        }
        src.push_str("on run -> int => f0()\n}");
        src
    };
    checked(&depth_ok);

    // a chain of 33 nested calls exceeds the bound
    let depth_too_deep = {
        let mut src = String::from("actor P {\n");
        for i in 0..33 {
            if i == 32 {
                src.push_str(&format!("fn f{i}() -> int => 0\n"));
            } else {
                src.push_str(&format!("fn f{i}() -> int => f{}()\n", i + 1));
            }
        }
        src.push_str("on run -> int => f0()\n}");
        src
    };
    assert_error(&depth_too_deep, "T017", "exceeds 32");
}

#[test]
fn deep_chains_ending_in_recursion_are_still_bounded() {
    // 33-deep chain whose leaf is self-recursive: recursion must not
    // contaminate the acyclic prefix out of the depth check
    let contaminated = {
        let mut src = String::from(
            "actor P {
",
        );
        for i in 0..32 {
            src.push_str(&format!("fn f{i}(n: int) -> int => f{}(n)\n", i + 1));
        }
        src.push_str(
            "fn f32(n: int) -> int => if n == 0 { 0 } else { f32(n - 1) }
",
        );
        src.push_str(
            "on run -> int => f0(0)
}",
        );
        src
    };
    assert_error(&contaminated, "T017", "exceeds 32");

    // the same leaf at depth 32 stays inside the bound
    let within_bound = {
        let mut src = String::from(
            "actor P {
",
        );
        for i in 0..31 {
            src.push_str(&format!("fn f{i}(n: int) -> int => f{}(n)\n", i + 1));
        }
        src.push_str(
            "fn f31(n: int) -> int => if n == 0 { 0 } else { f31(n - 1) }
",
        );
        src.push_str(
            "on run -> int => f0(0)
}",
        );
        src
    };
    checked(&within_bound);
}

#[test]
fn recursive_functions_do_not_trigger_depth_errors() {
    // direct recursion is allowed (the cycle is excluded from depth accounting)
    checked(
        "actor P { fn loop_it(n: int) -> int => if n == 0 { 0 } else { loop_it(n - 1) } on ping {} }",
    );
    // mutual recursion across three functions
    checked(
        r#"
        actor P {
          fn a(n: int) -> int => if n == 0 { 0 } else { b(n - 1) }
          fn b(n: int) -> int => if n == 0 { 0 } else { c(n - 1) }
          fn c(n: int) -> int => if n == 0 { 0 } else { a(n - 1) }
          on ping {}
        }
        "#,
    );
}
