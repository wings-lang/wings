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
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == code && diagnostic.message.contains(fragment)),
        "expected {code} containing {fragment:?}, got {:?}",
        analysis.diagnostics
    );
}

#[test]
fn non_capturing_closures_flow_through_function_typed_parameters() {
    let analysis = checked(
        r#"
        actor Closures {
            state total = 0
            fn apply(f: fn(int) -> int, x: int) -> int { f(x) }
            on run {
                let inc = |x: int| -> int { x + 1 };
                let double = |x: int| -> int { x * 2 };
                let alias = inc;
                let chosen = if true { inc } else { double };
                total = apply(inc, 1) + apply(double, 2) + alias(3) + chosen(4)
            }
        }
        "#,
    );
    assert!(analysis.diagnostics.is_empty());
}

#[test]
fn closure_arguments_must_match_the_function_type() {
    assert_error(
        r#"
        actor Closures {
            fn apply(f: fn(int) -> int, x: int) -> int { f(x) }
            on run {
                let wide = |x: str| -> int { x.len() };
                let _ = apply(wide, 1)
            }
        }
        "#,
        "T005",
        "expected fn(int) -> int",
    );
    assert_error(
        r#"
        actor Closures {
            fn apply(f: fn(int) -> int, x: int) -> int { f(x) }
            on run {
                let inc = |x: int| -> int { x + 1 };
                let _ = apply(inc, "no")
            }
        }
        "#,
        "T005",
        "expected int",
    );
}

#[test]
fn function_types_are_rejected_outside_function_parameters_and_locals() {
    assert_error(
        "actor P { on set(f: fn(int) -> int) {} }",
        "T011",
        "fn(int) -> int is not supported in message parameters",
    );
    assert_error(
        "actor P { on ask_it -> fn(int) -> int { fail() } }",
        "T011",
        "fn(int) -> int is not supported as a message reply",
    );
    assert_error(
        "actor P { state f: fn(int) -> int = 0; on run {} }",
        "T018",
        "function values cannot be stored in actor state",
    );
    assert_error(
        "struct S { f: fn(int) -> int } actor P { on run {} }",
        "T019",
        "function values cannot be stored in struct fields",
    );
    assert_error(
        "enum E { One(fn(int) -> int) } actor P { on run {} }",
        "T019",
        "function values cannot be stored in enum variants",
    );
    assert_error(
        "fn make() -> fn(int) -> int { fail() } actor P { on run {} }",
        "T002",
        "functions cannot return function values",
    );
    assert_error(
        "fn outer(f: fn(fn(int) -> int) -> int) -> int { 0 } actor P { on run {} }",
        "T002",
        "function types cannot contain function parameters or results",
    );
    assert_error(
        "type F = fn(int) -> int actor P { fn apply(f: F?, x: int) -> int { 0 } on run {} }",
        "T002",
        "cannot be optional",
    );
    assert_error(
        r#"
        actor P {
            on run(flag: bool) -> int {
                let inc = |v: int| -> int { v + 1 };
                let o = if flag { inc } else { null };
                match o { null => 0, f => f(1) }
            }
        }
        "#,
        "T002",
        "function values cannot be optional",
    );
    assert_error(
        "actor P { fn apply(fs: [fn(int) -> int]) -> int { 0 } on run {} }",
        "T002",
        "cannot be stored in a list",
    );
    assert_error(
        "actor P { fn apply(m: map<int, fn(int) -> int>) -> int { 0 } on run {} }",
        "T002",
        "cannot be stored as a map value",
    );
}

#[test]
fn capturing_closures_flow_through_function_typed_parameters() {
    let analysis = checked(
        r#"
        actor Closures {
            state total = 0
            fn apply(f: fn(int) -> int, x: int) -> int { f(x) }
            fn forward(f: fn(int) -> int, x: int) -> int { apply(f, x) }
            fn apply_text(f: fn(str) -> str, text: str) -> str { f(text) }
            on run(delta: int, value: int) {
                let add = |x: int| capture(delta: int) -> int { x + delta };
                let alias = add;
                let chosen = if delta > 0 { add } else { alias };
                total = apply(add, value) + forward(alias, value) + chosen(value)
            }
            on text(prefix: str, value: str) -> str {
                let wrap = |text: str| capture(prefix: str) -> str { prefix + text };
                apply_text(wrap, value)
            }
        }
        "#,
    );
    assert!(analysis.diagnostics.is_empty());
}
