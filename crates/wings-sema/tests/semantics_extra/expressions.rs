use super::*;

// ---------------------------------------------------------------------------
// Literals, arithmetic and comparison operators
// ---------------------------------------------------------------------------

#[test]
fn integer_arithmetic_produces_int_and_comparisons_produce_bool() {
    checked(&handler(
        "let a = 1 + 2 - 3 * 4 / 5 % 6; let b = -a; let c = a < b; let d = a <= b; let e = a > b; let f = a >= b; if c && d || e == f { 1 } else { 0 }",
    ));
    assert_error(&handler("1 + \"a\""), "T005", "expected int");
    assert_error(&handler("\"a\" - \"b\""), "T005", "expected int");
    assert_error(&handler("1 < true"), "T005", "expected int");
    assert_error(&handler("true <= 1"), "T005", "expected int");
    assert_error(&handler("1 > \"x\""), "T005", "expected int");
    assert_error(&handler("-\"text\""), "T005", "expected int");
    assert_error(&handler("!\"text\""), "T005", "expected bool");
}

#[test]
fn equality_requires_matching_scalar_types() {
    checked(&handler("if 1 == 2 && 3 != 4 { 1 } else { 0 }"));
    checked(&handler(
        "if true == false || true != false { 1 } else { 0 }",
    ));
    checked(&handler("if \"a\" == \"b\" { 1 } else { 0 }"));
    assert_error(
        &handler("1 == true"),
        "T005",
        "cannot compare int with bool",
    );
    assert_error(
        &handler("true == 1"),
        "T005",
        "cannot compare bool with int",
    );
    assert_error(
        &handler("\"a\" != 1"),
        "T005",
        "cannot compare str with int",
    );
    assert_error(&handler("() == ()"), "T005", "expected int, found bool");
}

#[test]
fn unit_values_and_literals_typecheck() {
    checked(&handler("let u = (); u; value"));
    let analysis = checked("actor P { state u = (); on read {} }");
    let state = analysis
        .symbols
        .iter()
        .find(|s| s.kind == SymbolKind::State)
        .unwrap();
    assert_eq!(state.ty, Type::Unit);
}

// ---------------------------------------------------------------------------
// If / else typing
// ---------------------------------------------------------------------------

#[test]
fn if_expressions_require_bool_conditions_and_matching_branches() {
    checked(&handler(
        "if value > 0 { 1 } else if value == 0 { 0 } else { 2 }",
    ));
    checked(&handler("if true { count = 1 }; value"));
    assert_error(
        &handler("if 1 { count = 1 }; value"),
        "T005",
        "expected bool",
    );
    assert_error(
        &handler("if \"x\" { count = 1 }; value"),
        "T005",
        "expected bool",
    );
    // Branch type mismatch
    assert_error(
        &handler("if true { 1 } else { \"x\" }"),
        "T005",
        "expected int",
    );
    // An if without else must produce unit in the then-branch
    assert_error(&handler("if true { 1 }; value"), "T005", "expected ()");
    // Mismatched scalar kinds
    assert_error(
        &handler("if true { true } else { 0 }"),
        "T005",
        "expected bool",
    );
}

#[test]
fn if_branches_unify_null_with_pid() {
    checked(
        r#"
        actor P {
          state parent: pid? = null
          on pick(flag: bool) -> pid? {
            if flag { null } else { self }
          }
        }
        "#,
    );
    checked(
        r#"
        actor P {
          state parent: pid? = null
          on pick(flag: bool) -> pid? {
            if flag { self } else { null }
          }
        }
        "#,
    );
    // A bare pid and a typed pid do not unify through if
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          on pick(flag: bool) -> int {
            let both = if flag { spawn W() } else { self }
            0
          }
        }
        "#,
        "T005",
        "expected pid<W>",
    );
}

// ---------------------------------------------------------------------------
// While and for loops
// ---------------------------------------------------------------------------

#[test]
fn while_loops_require_bool_conditions_and_unit_bodies() {
    checked(&handler("while count < 10 { count += 1 }; count"));
    checked(&handler(
        "var mut_done = false; while !mut_done { mut_done = true }; count",
    ));
    assert_error(
        &handler("while 1 { count += 1 }; count"),
        "T005",
        "expected bool",
    );
    assert_error(
        &handler("while count < 3 { count += 1; 7 }; count"),
        "T005",
        "expected ()",
    );
}

#[test]
fn for_range_loops_type_bounds_and_bind_int_variables() {
    checked(&handler(
        "for i in 0..10 { count += i }; for j in 0..=3 { count += j }; for _ in 0..2 { count += 1 }; count",
    ));
    assert_error(
        &handler("for i in true..10 { count += i }; count"),
        "T005",
        "expected int",
    );
    assert_error(
        &handler("for i in 0..\"x\" { count += i }; count"),
        "T005",
        "expected int",
    );
    // Loop body must be unit
    assert_error(
        &handler("for i in 0..2 { i }; count"),
        "T005",
        "expected ()",
    );
    // The loop variable is an int inside the body
    assert_error(
        &handler("for i in 0..2 { let s: str = i }; count"),
        "T005",
        "expected str",
    );
    // Loop variable does not leak outside the body
    assert_error(
        &handler("for i in 0..2 { count += i }; i"),
        "T006",
        "unknown name 'i'",
    );
}

#[test]
fn for_list_loops_require_int_lists_and_bind_int_elements() {
    checked(&handler(
        "for x in [1, 2, 3] { count += x }; for _ in [4] { count += 1 }; count",
    ));
    assert_error(
        &handler("for x in 5 { count += x }; count"),
        "T005",
        "expects a list '[T]'",
    );
    assert_error(
        &handler("for x in \"abc\" { count += x }; count"),
        "T005",
        "expects a list '[T]'",
    );
    assert_error(
        &handler("for x in [1] { let b: bool = x }; count"),
        "T005",
        "expected bool",
    );
    assert_error(
        &handler("for x in [1] { count += x }; x"),
        "T006",
        "unknown name 'x'",
    );
}

#[test]
fn loop_variable_names_must_be_snake_case() {
    assert_error(
        &handler("for Bad in 0..2 { count += 1 }; count"),
        "T020",
        "snake_case",
    );
    assert_error(
        &handler("for Bad in [1] { count += 1 }; count"),
        "T020",
        "snake_case",
    );
    checked(&handler(
        "for good_name in 0..2 { count += good_name }; count",
    ));
}

// ---------------------------------------------------------------------------
// Match expressions
// ---------------------------------------------------------------------------

#[test]
fn match_scrutinee_types_are_restricted() {
    assert_error(
        "actor P { on f -> int => match json::null() { _ => 0 } }",
        "T005",
        "match supports",
    );
    // maps are not supported scrutinees
    assert_error(
        "actor P { state m: map<int, int> = #{}; on f -> int => match m { _ => 0 } }",
        "T005",
        "match supports",
    );
    // structs are supported scrutinees (P1a-4)
    checked(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f -> int => match a { A { x } => x } }",
    );
    // unit is not supported
    assert_error(
        "actor P { on f -> int => match () { _ => 0 } }",
        "T005",
        "match supports",
    );
    // str scrutinee with literal arms plus wildcard is fine
    checked(r#"actor P { on f(s: str) -> int => match s { "a" => 1, "b" => 2, _ => 0 } }"#);
}

#[test]
fn match_pattern_types_must_match_the_scrutinee() {
    assert_error(
        "actor P { on f(n: int) -> int => match n { \"a\" => 1, _ => 0 } }",
        "T005",
        "expected int, found str",
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { true => 1, _ => 0 } }",
        "T005",
        "expected int, found bool",
    );
    assert_error(
        "actor P { on f(s: str) -> int => match s { 1 => 1, _ => 0 } }",
        "T005",
        "expected str, found int",
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { [] => 1, _ => 0 } }",
        "T005",
        "expected list '[T]', found int",
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { [h, ..t] => h, _ => 0 } }",
        "T005",
        "expected list '[T]', found int",
    );
}

#[test]
fn match_null_patterns_require_pid_scrutinees() {
    checked(
        r#"
        actor P {
          state parent: pid? = null
          on probe -> int {
            match parent {
              null => 0,
              _ => 1,
            }
          }
        }
        "#,
    );
    assert_error(
        "actor P { on f(n: int) -> int => match n { null => 0, _ => 1 } }",
        "T005",
        "expected optional type 'T?' for 'null' pattern",
    );
}

#[test]
fn match_arms_must_agree_on_result_type() {
    assert_error(
        "actor P { on f(n: int) -> int => match n { 0 => 1, _ => \"x\" } }",
        "T005",
        "expected int",
    );
    assert_error(
        "actor P { on f(b: bool) -> int => match b { true => true, false => false } }",
        "T005",
        "expected int",
    );
    checked("actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => h } }");
}

#[test]
fn match_cons_bindings_are_typed_and_scoped() {
    checked(
        r#"
        actor P {
          state total = 0
          on sum(xs: [int]) -> int {
            match xs {
              [] => 0,
              [head, ..tail] => head + if tail.is_empty() { 0 } else { 1 },
            }
          }
        }
        "#,
    );
    // head is an int, tail is an [int]
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => h + t } }",
        "T005",
        "expected int",
    );
    // tail bindings support list methods
    checked(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => if t.is_empty() { h } else { match t { [h2, .._] => h + h2, [] => h } } } }",
    );
    // duplicate binding names in one pattern are rejected
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [x, ..x] => x } }",
        "T004",
        "duplicate pattern binding",
    );
    // pattern bindings must be snake_case
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [Head, ..t] => 1 } }",
        "T020",
        "snake_case",
    );
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..Tail] => 1 } }",
        "T020",
        "snake_case",
    );
    // wildcard bindings are accepted
    checked("actor P { on f(xs: [int]) -> int => match xs { [] => 0, [_, .._] => 1 } }");
}

#[test]
fn match_exhaustiveness_and_reachability() {
    // bool with both arms is exhaustive without a wildcard
    checked("actor P { on f(b: bool) -> int => match b { true => 1, false => 0 } }");
    // list with [] and cons is exhaustive without a wildcard
    checked("actor P { on f(xs: [int]) -> int => match xs { [] => 0, [h, ..t] => h } }");
    // bool missing one side
    assert_error(
        "actor P { on f(b: bool) -> int => match b { false => 0 } }",
        "T005",
        "non-exhaustive",
    );
    // list missing the cons case
    assert_error(
        "actor P { on f(xs: [int]) -> int => match xs { [h, ..t] => h } }",
        "T005",
        "non-exhaustive",
    );
    // string literals never suffice
    assert_error(
        r#"actor P { on f(s: str) -> int => match s { "a" => 1 } }"#,
        "T005",
        "non-exhaustive",
    );
    // pid? requires a wildcard or binding arm even with a null arm
    assert_error(
        "actor P { state p: pid? = null; on f -> int => match p { null => 0 } }",
        "T005",
        "non-exhaustive",
    );
    // arms after a wildcard are unreachable
    assert_error(
        "actor P { on f(b: bool) -> int => match b { _ => 0, true => 1 } }",
        "T005",
        "unreachable",
    );
}

#[test]
fn match_rejects_repeated_cases_and_arms_after_full_coverage() {
    for (ty, arms) in [
        ("int", "1_000 => 1, 1s => 2, _ => 0"),
        ("str", r#""hi" => 1, "hi" => 2, _ => 0"#),
        ("pid?", "null => 1, null => 2, _ => 0"),
        ("bool", "true => 1, true => 2, false => 0"),
        ("bool", "false => 0, true => 1, _ => 2"),
        ("[int]", "[] => 0, [] => 1, [_, .._] => 2"),
        ("[int]", "[head, ..tail] => head, [_, .._] => 0, [] => 0"),
        ("[int]", "[] => 0, [_, .._] => 1, _ => 2"),
    ] {
        assert_error(
            &format!("actor P {{ on f(value: {ty}) -> int => match value {{ {arms} }} }}"),
            "T005",
            "unreachable match arm",
        );
    }
}
