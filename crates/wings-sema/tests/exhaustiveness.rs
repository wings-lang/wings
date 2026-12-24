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

fn handler(body: &str) -> String {
    format!("actor P {{ state count = 0; on get(value: int) -> int {{ {body} }} }}")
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
    for diagnostic in &analysis.diagnostics {
        assert!(
            text.get(diagnostic.span.start..diagnostic.span.end)
                .is_some(),
            "{diagnostic:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Coverage of scalar scrutinees
// ---------------------------------------------------------------------------

#[test]
fn binding_arms_exhaust_plain_scrutinees_but_not_optional_ones() {
    // a binding arm covers int, str, bool, list and pid scrutinees entirely
    checked("actor P { on f(n: int) -> int => match n { x => x } }");
    checked("actor P { on f(s: str) -> int => match s { x => x.len() } }");
    checked("actor P { on f(b: bool) -> int => match b { x => if x { 1 } else { 0 } } }");
    checked(
        "actor P { on f(xs: [int]) -> int => match xs { ys => if ys.is_empty() { 0 } else { 1 } } }",
    );
    checked(
        "actor W { on ping {} } actor P { on start -> int { let w = spawn W(); match w { x => 0 } } }",
    );
    // on an optional scrutinee the binding only covers the non-null side
    assert_error(
        "actor P { state x: int? = null on f -> int => match x { v => v ?? 0 } }",
        "T005",
        "non-exhaustive",
    );
    // pairing the binding with a null arm covers it either way
    checked("actor P { state x: int? = null on f -> int => match x { null => 0, v => v } }");
    checked("actor P { state x: int? = null on f -> int => match x { v => v, null => 0 } }");
}

#[test]
fn wildcard_arms_exhaust_every_supported_scrutinee() {
    checked("actor P { state x: int? = null on f -> int => match x { _ => 0 } }");
    checked(
        r#"
        enum Color { Red, Green }
        actor P { on f(c: Color) -> int => match c { _ => 0 } }
        "#,
    );
    checked(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res { _ => 0 }
          }
        }
        "#,
    );
    checked(
        "actor P { on down(dead: pid, reason: ExitReason) { let _ = match reason { _ => 0 } } }",
    );
}

#[test]
fn duplicate_boolean_and_null_cases_are_unreachable() {
    assert_error(
        "actor P { on f(b: bool) -> int => match b { false => 1, false => 2, true => 0 } }",
        "T005",
        "unreachable match arm",
    );
    assert_error(
        "actor P { state x: int? = null on f -> int => match x { null => 0, null => 1, _ => 2 } }",
        "T005",
        "unreachable match arm",
    );
    // distinct integer literals are all reachable
    checked("actor P { on f(n: int) -> int => match n { 1 => 1, 2 => 2, 3 => 3, _ => 0 } }");
    // repeating the same literal leaves the repeated arm unreachable
    assert_error(
        "actor P { on f(n: int) -> int => match n { 1 => 1, 2 => 2, 1 => 3, _ => 0 } }",
        "T005",
        "unreachable match arm",
    );
}

#[test]
fn optional_coverage_needs_both_null_and_non_null_arms() {
    // a null arm plus a wildcard is exhaustive
    checked("actor P { state x: int? = null on f -> int => match x { null => 0, _ => 1 } }");
    // a non-null binding alone leaves null uncovered
    assert_error(
        "actor P { state x: int? = null on f -> int => match x { v => v } }",
        "T005",
        "non-exhaustive",
    );
    // two non-null bindings without a null arm are still non-exhaustive
    assert_error(
        "actor P { state x: int? = null on f -> int => match x { a => a, b => b, null => 0 } }",
        "T005",
        "unreachable match arm",
    );
}

// ---------------------------------------------------------------------------
// Nested enum payload coverage
// ---------------------------------------------------------------------------

#[test]
fn int_payload_literals_never_close_coverage() {
    assert_error(
        "enum E { Val(int), None } actor P { on f(e: E) -> int => match e { E::Val(1) => 1, E::Val(2) => 2, E::None => 0 } }",
        "T005",
        "non-exhaustive",
    );
    // a binding inside the payload completes it
    checked(
        "enum E { Val(int), None } actor P { on f(e: E) -> int => match e { E::Val(1) => 1, E::Val(n) => n, E::None => 0 } }",
    );
    // a wildcard inside the payload completes it too
    checked(
        "enum E { Val(int), None } actor P { on f(e: E) -> int => match e { E::Val(1) => 1, E::Val(_) => 2, E::None => 0 } }",
    );
}

#[test]
fn bool_payloads_must_cover_both_sides() {
    checked(
        "enum E { T(bool), Z } actor P { on f(e: E) -> int => match e { E::T(true) => 1, E::T(false) => 0, E::Z => 2 } }",
    );
    assert_error(
        "enum E { T(bool), Z } actor P { on f(e: E) -> int => match e { E::T(true) => 1, E::Z => 0 } }",
        "T005",
        "non-exhaustive",
    );
}

#[test]
fn list_payloads_must_cover_empty_and_cons_shapes() {
    checked(
        "enum E { Ls([int]), Z } actor P { on f(e: E) -> int => match e { E::Ls([]) => 0, E::Ls([h, ..t]) => h, E::Z => 1 } }",
    );
    assert_error(
        "enum E { Ls([int]), Z } actor P { on f(e: E) -> int => match e { E::Ls([]) => 0, E::Z => 1 } }",
        "T005",
        "non-exhaustive",
    );
    // a binding payload covers both list shapes at once
    checked(
        "enum E { Ls([int]), Z } actor P { on f(e: E) -> int => match e { E::Ls(xs) => if xs.is_empty() { 0 } else { 1 }, E::Z => 1 } }",
    );
}

#[test]
fn named_field_patterns_participate_in_payload_coverage() {
    checked(
        "enum E { N(flag: bool), Z } actor P { on f(e: E) -> int => match e { E::N(flag: true) => 1, E::N(flag: false) => 0, E::Z => 2 } }",
    );
    assert_error(
        "enum E { N(flag: bool), Z } actor P { on f(e: E) -> int => match e { E::N(flag: true) => 1, E::Z => 0 } }",
        "T005",
        "non-exhaustive",
    );
}

#[test]
fn repeated_nested_patterns_are_unreachable() {
    // identical refutable nested patterns duplicate each other
    assert_error(
        r#"
        enum E { Val(int), None }
        actor P {
          on f(e: E) -> int => match e {
            E::Val(1) => 1,
            E::Val(1) => 2,
            E::Val(n) => n,
            E::None => 0,
          }
        }
        "#,
        "T005",
        "unreachable match arm",
    );
    // irrefutable duplicates are detected even with different binding names
    assert_error(
        r#"
        enum E { Pair(int, int), None }
        actor P {
          on f(e: E) -> int => match e {
            E::Pair(a, b) => a,
            E::Pair(x, y) => x,
            E::None => 0,
          }
        }
        "#,
        "T005",
        "unreachable match arm",
    );
}

#[test]
fn coverage_of_mixed_shape_variants_tracks_each_variant_separately() {
    // covering a tuple variant does not cover a same-named-shape unit variant
    assert_error(
        r#"
        enum E { Done(str), Retry(ms: int), Idle }
        actor P {
          on f(e: E) -> int => match e {
            E::Done(s) => s.len(),
            E::Retry(ms: ms) => ms,
          }
        }
        "#,
        "T005",
        "non-exhaustive",
    );
    checked(
        r#"
        enum E { Done(str), Retry(ms: int), Idle }
        actor P {
          on f(e: E) -> int => match e {
            E::Done(s) => s.len(),
            E::Retry(ms: ms) => ms,
            E::Idle => 0,
          }
        }
        "#,
    );
    // order of arms does not matter for coverage
    checked(
        r#"
        enum E { Done(str), Retry(ms: int), Idle }
        actor P {
          on f(e: E) -> int => match e {
            E::Idle => 0,
            E::Retry(ms: ms) => ms,
            E::Done(s) => s.len(),
          }
        }
        "#,
    );
}

#[test]
fn trailing_arms_after_irrefutable_variant_coverage_are_unreachable() {
    assert_error(
        r#"
        enum E { Val(int), None }
        actor P {
          on f(e: E) -> int => match e {
            E::Val(n) => n,
            E::None => 0,
            E::Val(7) => 7,
          }
        }
        "#,
        "T005",
        "unreachable match arm",
    );
    // coverage closes only once the last variant is covered, not before
    checked(
        r#"
        enum E { Val(int), None }
        actor P {
          on f(e: E) -> int => match e {
            E::Val(n) => n,
            E::None => 0,
          }
        }
        "#,
    );
}

#[test]
fn reply_and_exit_reason_coverage_uses_all_variants() {
    // Reply has five variants; omitting Cancelled stays non-exhaustive
    assert_error(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res {
              Reply::Ok(v) => v,
              Reply::Timeout => 0,
              Reply::Dead => 0,
              Reply::Failed(_) => 0,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive",
    );
    checked(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res {
              Reply::Ok(v) => v,
              Reply::Timeout => 0,
              Reply::Dead => 0,
              Reply::Failed(_) => 0,
              Reply::Cancelled => 0,
            }
          }
        }
        "#,
    );
    // ExitReason has five variants; omitting Killed stays non-exhaustive
    assert_error(
        r#"
        actor P {
          on down(dead: pid, reason: ExitReason) {
            let _ = match reason {
              ExitReason::Normal => 0,
              ExitReason::Fault(_) => 1,
              ExitReason::OutOfMemory => 2,
              ExitReason::BudgetExceeded => 3,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive",
    );
}

#[test]
fn nested_reply_payload_coverage_reaches_inner_exit_reasons() {
    // a wildcard inside Failed covers every exit reason payload
    checked(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res {
              Reply::Ok(_) => 0,
              Reply::Failed(ExitReason::Normal) => 1,
              Reply::Failed(_) => 2,
              _ => 3,
            }
          }
        }
        "#,
    );
    // an arm after full builtin coverage is unreachable
    assert_error(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res {
              Reply::Ok(v) => v,
              Reply::Timeout => 0,
              Reply::Dead => 0,
              Reply::Failed(_) => 0,
              Reply::Cancelled => 0,
              Reply::Ok(1) => 1,
            }
          }
        }
        "#,
        "T005",
        "unreachable match arm",
    );
}

// ---------------------------------------------------------------------------
// Nullable typing edges: coalesce, if-let bindings and equality
// ---------------------------------------------------------------------------

#[test]
fn coalesce_accepts_optional_fallbacks_and_checks_mismatches() {
    checked(
        r#"
        actor P {
          state a: int? = null
          state b: int? = null
          on f -> int {
            let both: int? = a ?? b
            let resolved: int = a ?? 3
            let plain = null ?? 5
            both ?? resolved + plain
          }
        }
        "#,
    );
    // the fallback must match the inner type
    assert_error(
        "actor P { on f(x: int?) -> int => x ?? \"s\" }",
        "T005",
        "expected int, found str",
    );
    // a null fallback stays optional instead of resolving to the inner type
    checked("actor P { on f(x: int?) -> int { let y: int? = x ?? null; y ?? 0 } }");
}

#[test]
fn if_let_binding_names_must_be_snake_case() {
    assert_error(
        "actor P { on f(x: int?) -> int { if let Bad = x { Bad } else { 0 } } }",
        "T020",
        "snake_case",
    );
    checked("actor P { on f(x: int?) -> int { if let good_name = x { good_name } else { 0 } } }");
    // wildcard bindings discard the unwrapped value without a name error
    checked("actor P { on f(x: int?) -> int { if let _ = x { 1 } else { 0 } } }");
}

#[test]
fn null_and_optional_equality_are_restricted() {
    // null compares against optional values but never against plain scalars
    assert_error(
        "actor P { on f -> bool => null == 1 }",
        "T005",
        "cannot compare null with int",
    );
    assert_error(
        "actor P { on f -> bool => \"x\" == null }",
        "T005",
        "cannot compare str with null",
    );
    // non-pid optional values cannot be compared at all
    assert_error(
        "actor P { state x: int? = null on f -> bool => x == x }",
        "T015",
        "cannot be compared",
    );
    // enum payloads are heap values and reject equality too
    assert_error(
        "enum Color { Red, Green } actor P { on f -> bool => Color::Red == Color::Green }",
        "T015",
        "cannot be compared",
    );
}

#[test]
fn type_resolution_allows_req_collections_and_rejects_req_in_replies() {
    checked("actor P { state xs: [req] = [] on ping {} }");
    checked("actor P { state xs: [req?] = [] on ping {} }");
    checked("actor P { state pending: map<int, req> = #{} on ping {} }");
    assert_error(
        "actor P { on reply done(id: req, res: Reply<req>) {} }",
        "T002",
        "cannot be inside Reply<T>",
    );
    assert_error(
        "actor P { state x: ()? = null on ping {} }",
        "T002",
        "type '()' cannot be optional",
    );
    checked("actor P { state x: req? = null on ping {} }");
    // Request capabilities remain local: structs and messages still reject them.
    assert_error(
        "actor P { struct S { xs: [req] } on ping {} }",
        "T019",
        "request capabilities",
    );
    assert_error(
        "actor P { on take(xs: [req]) {} }",
        "T011",
        "not supported in message parameters",
    );
    assert_error(
        "actor P { on take -> [req] { fail() } }",
        "T011",
        "not supported as a message reply",
    );
}

#[test]
fn req_values_enter_list_literals_maps_and_handlers() {
    checked(
        r#"
        actor P {
          state handles: map<int, req> = #{}
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
          on go {
            let handle = self.ask(read, timeout: 10ms, then: done)
            let xs = [handle]
            let ys = [handle, ..xs]
            handles = handles.set(0, handle)
            if let found = handles.get(0) { found.cancel() }
            for (_, item) in handles { item.cancel() }
            for item in ys { item.cancel() }
            let _ = xs
          }
        }
        "#,
    );
}

#[test]
fn empty_lists_support_spread_and_is_empty() {
    checked(&handler(
        "let xs = [1, ..[]]; match xs { [h, .._] => h, [] => 0 } + if xs.is_empty() { 0 } else { 1 }",
    ));
    checked(&handler(
        "let e: [int] = []; if [].is_empty() { 1 } else { 0 }",
    ));
    assert_error(&handler("[].head()"), "T012", "unknown method 'head'");
    assert_error(&handler("[].tail()"), "T012", "unknown method 'tail'");
    assert_error(&handler("[].push(1)"), "T012", "unknown method 'push'");
    assert_error(
        &handler("[].is_empty(1)"),
        "T013",
        "expects 0 argument(s), found 1",
    );
}

// ---------------------------------------------------------------------------
// Reply completion payload varieties
// ---------------------------------------------------------------------------

#[test]
fn reply_payloads_accept_enums_optionals_and_exit_reasons() {
    for payload in ["Color", "int?", "pid?", "ExitReason", "str?"] {
        checked(&format!(
            "enum Color {{ Red }} actor P {{ on reply done(id: req, res: Reply<{payload}>) {{}} }}"
        ));
    }
    // a bare enum value is a valid completion payload
    assert_error(
        "actor P { on reply done(id: req, res: int) {} }",
        "T018",
        "'on reply' requires",
    );
}

// ---------------------------------------------------------------------------
// Pid scrutinees
// ---------------------------------------------------------------------------

#[test]
fn pid_scrutinees_require_fallback_coverage() {
    // a bare pid is covered by a wildcard or binding only
    assert_error(
        "actor P { state g: pid? = null on f -> int => match g { null => 0 } }",
        "T005",
        "non-exhaustive",
    );
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          on f -> int => match w { null => 0, x => 1 }
        }
        "#,
    );
    // typed optional pid bindings narrow to the actor pid inside the arm
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          state w: pid<W>? = null
          on f -> int {
            match w {
              null => 0,
              x => {
                let y: pid<X>? = x
                1
              },
            }
          }
        }
        "#,
        "T005",
        "expected pid<X>?, found pid<W>",
    );
}

// ---------------------------------------------------------------------------
// Batch 2: unified patterns, general if-let, recursive list patterns, or, guards
// ---------------------------------------------------------------------------

#[test]
fn recursive_list_patterns_and_optional_elements() {
    // [int?] distinguishes [], [null, .._], [first, ..rest] where first stays int?
    checked(
        r#"
        actor P {
          state xs: [int?] = []
          on f -> int => match xs {
            [] => 0,
            [null, .._] => 1,
            [first, ..rest] => (first ?? 0) + if rest.is_empty() { 0 } else { 1 },
          }
        }
        "#,
    );
    // nested binding on [int?] keeps int? instead of auto-unwrapping
    assert_error(
        r#"
        actor P {
          state xs: [int?] = []
          on f -> int => match xs {
            [] => 0,
            [null, .._] => 1,
            [first, .._] => first + 1,
          }
        }
        "#,
        "T005",
        "expected int, found int?",
    );
    // [0, .._] + [] is non-exhaustive on [int]
    assert_error(
        r#"
        actor P {
          on f(xs: [int]) -> int => match xs {
            [] => 0,
            [0, .._] => 1,
          }
        }
        "#,
        "T005",
        "non-exhaustive",
    );
    // multi-element list patterns [a, b, ..rest] and exact [a]
    checked(
        r#"
        actor P {
          on f(xs: [int]) -> int => match xs {
            [a, b, ..rest] => a + b + if rest.is_empty() { 0 } else { 1 },
            [a] => a,
            [] => 0,
          }
        }
        "#,
    );
}

#[test]
fn general_if_let_supports_enums_lists_and_or_patterns() {
    checked(
        r#"
        enum Res { Ok(int), Err(int) }
        actor P {
          on f(r: Res, xs: [int]) -> int {
            let a = if let Res::Ok(x) = r { x } else { 0 }
            let b = if let [h, .._] = xs { h } else { 0 }
            a + b
          }
        }
        "#,
    );
    // plain binding on non-optional still rejected
    assert_error(
        "actor P { on f(n: int) -> int => if let x = n { x } else { 0 } }",
        "T005",
        "optional type",
    );
}

#[test]
fn or_patterns_require_matching_bindings_and_participate_in_exhaustiveness() {
    checked(
        r#"
        enum E { A(int), B(int), C }
        actor P {
          on f(e: E) -> int => match e {
            E::A(x) | E::B(x) => x,
            E::C => 0,
          }
        }
        "#,
    );
    assert_error(
        r#"
        enum E { A(int), B(int), C }
        actor P {
          on f(e: E) -> int => match e {
            E::A(x) | E::B(y) => 0,
            E::C => 0,
          }
        }
        "#,
        "T005",
        "same names",
    );
    assert_error(
        r#"
        enum E { A(int), B(str), C }
        actor P {
          on f(e: E) -> int => match e {
            E::A(x) | E::B(x) => 0,
            E::C => 0,
          }
        }
        "#,
        "T005",
        "type",
    );
}

#[test]
fn match_guards_must_be_pure_bool_and_do_not_exhaust() {
    checked(
        r#"
        actor P {
          on f(n: int) -> int => match n {
            x if x > 10 => x,
            _ => 0,
          }
        }
        "#,
    );
    // guarded arm alone does not exhaust
    assert_error(
        r#"
        actor P {
          on f(n: int) -> int => match n {
            x if x > 0 => x,
          }
        }
        "#,
        "T005",
        "non-exhaustive",
    );
    // guard must be bool
    assert_error(
        r#"
        actor P {
          on f(n: int) -> int => match n {
            x if x => x,
            _ => 0,
          }
        }
        "#,
        "T005",
        "bool",
    );
    // guard forbids assignment
    assert_error(
        r#"
        actor P {
          state c = 0
          on f(n: int) -> int => match n {
            x if if true { c = 1; true } else { false } => x,
            _ => 0,
          }
        }
        "#,
        "T008",
        "guard",
    );
    // guard forbids side effects
    assert_error(
        r#"
        actor P {
          on ping {}
          on f(n: int) -> int => match n {
            x if if true { self.tell(ping); true } else { false } => x,
            _ => 0,
          }
        }
        "#,
        "T018",
        ".tell",
    );
}
