use super::*;

// ---------------------------------------------------------------------------
// Method calls
// ---------------------------------------------------------------------------

#[test]
fn int_and_bool_methods() {
    checked(&handler(
        "let s = count.to_str(); let t = true.to_str(); s.len() + t.len()",
    ));
    assert_error(&handler("count.to_str(1)"), "T013", "expects 0 argument");
    assert_error(
        &handler("(1).missing()"),
        "T012",
        "unknown method 'missing'",
    );
    assert_error(&handler("true.len()"), "T012", "unknown method 'len'");
}

#[test]
fn str_methods_are_strictly_typed() {
    checked(
        r#"actor P {
          state text = "hello"
          on probe -> int {
            let n = text.len()
            let empty = text.is_empty()
            let ch = text.at(0)
            let sub = text[1..3]
            let head = text[..2]
            let tail = text[2..]
            let bytes = text.bytes()
            n + ch + sub.len() + head.len() + tail.len() + bytes.len()
          }
        }"#,
    );
    assert_error(
        r#"actor P { state t = ""; on f -> int => t.at("x") }"#,
        "T005",
        "expected int",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> str => t.slice(0, 1) }"#,
        "T012",
        "unknown method 'slice'",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> str => t[0..true] }"#,
        "T005",
        "expected int",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> int => t[0] }"#,
        "T005",
        "subscript requires",
    );
    assert_error(
        r#"actor P { state b = b"hi"; on f -> bytes => b.slice(0, 1) }"#,
        "T012",
        "unknown method 'slice'",
    );
    assert_error(
        r#"actor P { state b = b"hi"; on f -> int => b[0] }"#,
        "T005",
        "subscript requires",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> int => t.len(1) }"#,
        "T013",
        "expects 0 argument",
    );
    assert_error(
        r#"actor P { state t = ""; on f -> int => t.unknown() }"#,
        "T012",
        "unknown method 'unknown'",
    );
}

#[test]
fn int_list_methods_are_strictly_typed() {
    checked(&handler(
        "let xs = [1, 2]; let e = xs.is_empty(); let n = xs.len(); let ys = [3, ..xs]; match ys { [h, .._] => h + n, [] => 0 }",
    ));
    assert_error(&handler("[1, ..[\"x\"]]"), "T005", "expected int");
    assert_error(&handler("[1].is_empty(2)"), "T013", "expects 0 argument");
    assert_error(&handler("[1].len(1)"), "T013", "expected 0 arguments");
    assert_error(&handler("[1].join(\",\")"), "T012", "unknown method 'join'");
    assert_error(
        &handler("var xs = [1]; xs.push(2); 0"),
        "T012",
        "unknown method 'push'",
    );
    assert_error(&handler("[1].head()"), "T012", "unknown method 'head'");
    assert_error(&handler("[1].tail()"), "T012", "unknown method 'tail'");
    assert_error(&handler("[1].at(0)"), "T012", "unknown method 'at'");
}

#[test]
fn methods_on_unknown_receivers_do_not_cascade_errors() {
    // an unknown receiver suppresses method errors but still reports the name error
    let analysis = analyze(&handler("missing_name.len()"));
    assert!(
        analysis.diagnostics.iter().any(|d| d.code == "T006"),
        "{:?}",
        analysis.diagnostics
    );
    assert!(
        !analysis.diagnostics.iter().any(|d| d.code == "T012"),
        "{:?}",
        analysis.diagnostics
    );
}

// ---------------------------------------------------------------------------
// Static calls
// ---------------------------------------------------------------------------

#[test]
fn static_calls_validate_namespace_and_arity() {
    checked(&handler("let data = bytes::fill(4, 0); data.len()"));
    assert_error(&handler("bytes::fill(4)"), "T013", "expects 2 arguments");
    assert_error(
        &handler("bytes::fill(1, 2, 3)"),
        "T013",
        "expects 2 arguments",
    );
    assert_error(&handler("bytes::fill(\"x\", 0)"), "T005", "expected int");
    assert_error(&handler("bytes::fill(4, true)"), "T005", "expected int");
    assert_error(
        &handler("str::fill(4, 0)"),
        "T012",
        "unknown static function 'str::fill'",
    );
    assert_error(
        &handler("bytes::empty()"),
        "T012",
        "unknown static function 'bytes::empty'",
    );
}

// ---------------------------------------------------------------------------
// Lists
// ---------------------------------------------------------------------------

#[test]
fn list_literals_and_spread_tails_require_ints() {
    checked(&handler(
        "let xs = [1, 2, 3]; let ys = [0, ..xs]; match ys { [h, .._] => h, [] => 0 }",
    ));
    checked(&handler(
        "let empty: [int] = []; if empty.is_empty() { 1 } else { 0 }",
    ));
    checked(&handler(
        "let xs = [1]; let ys = [..xs]; match ys { [h, .._] => h, [] => 0 }",
    ));
    checked(&handler(
        "let bs = [true, false]; match bs { [true, .._] => 1, _ => 0 }",
    ));
    assert_error(&handler("[1, \"x\"]"), "T005", "expected int");
    assert_error(
        &handler("let bad = [..1]; value"),
        "T002",
        "list tail must be a list, found int",
    );
    assert_error(
        &handler("let bad = [1, ..[true]]; value"),
        "T005",
        "expected int, found bool",
    );
    // generic lists are supported in state and across actor boundaries
    checked("actor P { state xs: [str] = [] }");
    checked("actor P { state xs: [bool] = [] }");
    checked("actor P { on echo(xs: [str]) {} }");
    checked("actor P { on items -> [str] => [] }");
    assert_error(
        "actor P { on f { let xs = [] } }",
        "T002",
        "cannot infer list element type from '[]'",
    );
}

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

#[test]
fn struct_spread_bases_must_match_and_relax_missing_fields() {
    checked(
        r#"
        actor P {
          struct A { x: int, y: int }
          state a = A { x: 1, y: 2 }
          on bump -> int {
            let b = A { x: 9, ..a }
            let c = A { ..a }
            b.x + c.y
          }
        }
        "#,
    );
    // spread base of the wrong struct type is rejected
    assert_error(
        "actor P { struct A { x: int } struct B { x: int } state a = A { x: 1 }; on f -> A => A { ..B { x: 1 } } }",
        "T005",
        "expected A",
    );
    // spread base of a scalar type is rejected
    assert_error(
        "actor P { struct A { x: int } on f -> A => A { ..1 } }",
        "T005",
        "expected A",
    );
    // unknown fields in literals are rejected even with a spread base
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f -> A => A { z: 1, ..a } }",
        "T019",
        "unknown field 'z'",
    );
    // field value types are checked under a spread
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f -> A => A { x: true, ..a } }",
        "T005",
        "expected int",
    );
}

#[test]
fn struct_positional_calls_validate_arity_and_types() {
    checked("actor P { struct A { x: int, y: str } state a = A(1, \"s\"); on read -> int => a.x }");
    assert_error(
        "actor P { struct A { x: int, y: str } on f -> A => A(1) }",
        "T013",
        "expects 2 field(s), found 1",
    );
    assert_error(
        "actor P { struct A { x: int } on f -> A => A(1, 2) }",
        "T013",
        "expects 1 field(s), found 2",
    );
    assert_error(
        "actor P { struct A { x: int } on f -> A => A(true) }",
        "T005",
        "expected int",
    );
}

#[test]
fn struct_declarations_enforce_field_rules() {
    // up to 16 fields are accepted
    checked(
        "actor P { struct A { a: int, b: int, c: int, d: int, e: int, f: int, g: int, h: int, i: int, j: int, k: int, l: int, m: int, n: int, o: int, p: int } on read -> int => 0 }",
    );
    // duplicate struct fields
    assert_error(
        "actor P { struct A { x: int, x: int } on read -> int => 0 }",
        "T004",
        "duplicate struct field",
    );
    // struct field names must be snake_case
    assert_error(
        "actor P { struct A { BadField: int } on read -> int => 0 }",
        "T020",
        "snake_case",
    );
    // req cannot be stored in struct fields
    assert_error(
        "actor P { struct A { id: req } on read -> int => 0 }",
        "T019",
        "request capabilities",
    );
    // struct fields resolve types
    assert_error(
        "actor P { struct A { x: missing } on read -> int => 0 }",
        "T002",
        "unknown type 'missing'",
    );
}

#[test]
fn struct_names_collide_with_actors_and_reserved_names() {
    assert_error(
        "struct P { x: int } actor P { on ping {} }",
        "T004",
        "duplicate or reserved struct name",
    );
    // reserved builtin names are rejected as struct names
    assert_error(
        "struct int { x: int }",
        "T004",
        "duplicate or reserved struct name 'int'",
    );
    // PascalCase struct names are fine even when they differ from builtins only by case
    checked("struct Gc { x: int }");
    // a top-level struct duplicating another top-level struct
    assert_error(
        "struct A { x: int } struct A { y: int }",
        "T004",
        "duplicate or reserved struct name 'A'",
    );
}

#[test]
fn structs_can_be_shared_at_top_level_or_local_to_actors() {
    checked(
        r#"
        struct Shared { x: int }
        actor A {
          pub on take(v: Shared) {}
        }
        actor B {
          struct Local { y: int }
          state l = Local { y: 1 }
          on start {
            let a = spawn A()
            a.tell(take(Shared { x: l.y }))
          }
        }
        "#,
    );
    // actor-local structs are not visible in other actors
    assert_error(
        r#"
        actor A {
          struct Local { x: int }
          on take(v: Local) {}
        }
        actor B {
          state l = Local { x: 1 }
        }
        "#,
        "T002",
        "unknown struct 'Local'",
    );
}
