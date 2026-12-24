use wings_sema::analyze;

fn checked(source: &str) {
    let analysis = analyze(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        analysis.diagnostics
    );
}

fn assert_error(source: &str, code: &str, needle: &str) {
    let analysis = analyze(source);
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|d| d.code == code && d.message.contains(needle)),
        "expected {code} containing {needle:?}, got {:?}",
        analysis.diagnostics
    );
}

#[test]
fn only_mutable_map_bindings_allow_subscript_assignment() {
    checked(
        "actor Maps { state m: map<int, int> = #{} on put { var copy = m; copy[1] = 2; m[2] = copy[1] ?? 0 } }",
    );
    for body in [
        "let m = #{1: 2}; m[1] = 3",
        "var m = #{1: 2}; m[1] += 1",
        "var m = #{1: 2}; m[1] = null",
        "var m = #{1: 2}; m[false] = 2",
        "var values = [1]; values[0] = 2",
        "var data = b\"a\"; data[0] = 1",
        "var doc = json::object(); doc[\"id\"] = json::null()",
    ] {
        assert!(
            !wings_sema::analyze(&format!("actor Invalid {{ on run {{ {body} }} }}"))
                .diagnostics
                .is_empty(),
            "{body}"
        );
    }
}

#[test]
fn subscripts_check_the_receiver_and_key_types() {
    checked(
        r#"actor Index {
        on first(values: [int]) -> int? => values[0]
        on read(doc: json) -> json? => doc["name"]
        on entry(key: str) -> bool? => #{ "active": true }[key]
    }"#,
    );
    for invalid in [
        "[1][true]",
        "#{1: 2}[false]",
        "json::object()[false]",
        "true[0]",
        "[][0]",
    ] {
        let source = format!("actor Invalid {{ on run {{ let item = {invalid} }} }}");
        assert!(
            !wings_sema::analyze(&source).diagnostics.is_empty(),
            "{source}"
        );
    }
}

#[test]
fn return_break_continue_and_let_else_typecheck() {
    checked(
        r#"
        actor P {
          state total = 0
          state opt: int? = null

          fn sum_until(limit: int) -> int {
            var acc = 0
            for i in 0..=limit {
              if i == 2 { continue }
              if i == 5 { break }
              acc += i
            }
            if acc > 10 { return acc }
            acc
          }

          on bump(xs: [int]) -> int {
            let v = opt else { return 0 }
            let [head, .._] = xs else { return v }
            total += head
            total
          }

          on reset {
            let _ = opt else { return }
            total = 0
          }
        }
        "#,
    );
}

#[test]
fn return_newline_rule_and_type_checks() {
    // bare return followed by newline in unit handler does not swallow next statement
    checked(
        r#"
        actor P {
          state n = 0
          on f {
            if n == 0 {
              return
            }
            n = 1
          }
        }
        "#,
    );
    // bare return in non-unit handler is rejected
    assert_error(
        "actor P { on f -> int { return } }",
        "T005",
        "unit return type",
    );
    // return value type mismatch is rejected
    assert_error(
        "actor P { on f -> int { return true } }",
        "T005",
        "expected int, found bool",
    );
    // multiline return with parentheses works
    checked(
        r#"
        actor P {
          on f(a: int, b: int) -> int {
            return (
              a +
              b
            )
          }
        }
        "#,
    );
}

#[test]
fn break_continue_and_let_else_reject_invalid_positions() {
    assert_error("actor P { on f { break } }", "T008", "inside a loop");
    assert_error("actor P { on f { continue } }", "T008", "inside a loop");
    assert_error(
        "actor P { state x: int? = null; on f -> int { let v = x else { 0 }; v } }",
        "T005",
        "must diverge",
    );
    assert_error(
        "actor P { on f(n: int) -> int { let v = n else { return 0 }; v } }",
        "T005",
        "optional type",
    );
}

#[test]
fn labeled_loops_validate_label_targets_and_uniqueness() {
    checked(
        r#"
        actor Labels {
          state total = 0
          on run(xs: [int], entries: map<int, int>) -> int {
            var acc = 0
            'outer: for i in 0..3 {
              for j in 0..3 {
                if j == 1 { continue 'outer }
                if i == 2 { break 'outer }
                acc += i + j
              }
            }
            'list: for x in xs { if x > 0 { continue 'list } }
            'map: for (k, v) in entries { if k == 0 { break 'map } }
            'wait: while let [head, ..tail] = xs { continue 'wait }
            'condition: while acc > 0 { acc -= 1 }
            total += acc
            total
          }
        }
        "#,
    );
    assert_error(
        "actor P { on f { break 'missing } }",
        "T008",
        "unknown loop label 'missing'",
    );
    assert_error(
        "actor P { on f { 'outer: while true { break 'missing } } }",
        "T008",
        "unknown loop label 'missing'",
    );
    assert_error(
        "actor P { on f { 'outer: while true { 'outer: for i in 0..2 { break 'outer } } } }",
        "T008",
        "duplicate loop label 'outer'",
    );
    assert_error(
        "actor P { on f { 'outer: while true {} ; break 'outer } }",
        "T008",
        "unknown loop label 'outer'",
    );
}
