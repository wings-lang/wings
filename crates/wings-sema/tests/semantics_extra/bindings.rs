use super::*;

// ---------------------------------------------------------------------------
// Let bindings and scoping
// ---------------------------------------------------------------------------

#[test]
fn let_bindings_infer_types_and_enforce_annotations() {
    checked(&handler(
        "let x: int = 1; let y: str = \"a\"; let z: bool = true; x",
    ));
    checked(&handler("let x = 1; let y = x + 1; y"));
    assert_error(&handler("let x: int = true; x"), "T005", "expected int");
    assert_error(&handler("let x: bool = 1; x"), "T005", "expected bool");
    assert_error(&handler("let x: str = 1; x"), "T005", "expected str");
    // null cannot be inferred without an annotation
    assert_error(
        &handler("let x = null; x"),
        "T002",
        "cannot infer optional type",
    );
    checked(&handler("let x: pid? = null; value"));
}

#[test]
fn let_underscore_bindings_are_discarded_without_binding() {
    checked(&handler("let _ = 1; let _ = \"x\"; value"));
    // `_` does not introduce a usable binding
    assert_error(&handler("let _ = 1; _"), "T006", "unknown name");
}

#[test]
fn let_scopes_are_sequential_and_block_confined() {
    // Later lets can shadow nothing but sequential visibility holds
    checked(&handler("let x = 1; let y = x + 1; y"));
    // bindings inside if branches do not leak out
    assert_error(
        &handler("if true { let inner = 1 }; inner"),
        "T006",
        "unknown name 'inner'",
    );
    // bindings inside while bodies do not leak out
    assert_error(
        &handler("while count < 1 { let inner = 1; count += 1 }; inner"),
        "T006",
        "unknown name 'inner'",
    );
    // bindings inside match arms do not leak out
    assert_error(
        &handler("let r = match true { true => { let inner = 1; inner }, false => 0 }; inner"),
        "T006",
        "unknown name 'inner'",
    );
}

#[test]
fn local_names_must_be_snake_case() {
    assert_error(&handler("let Bad = 1; Bad"), "T020", "snake_case");
    assert_error(&handler("let badName = 1; badName"), "T020", "snake_case");
    checked(&handler("let good_name = 1; good_name"));
}

// ---------------------------------------------------------------------------
// Assignment rules
// ---------------------------------------------------------------------------

#[test]
fn compound_assignments_require_matching_types() {
    checked(&handler(
        "count += 1; count -= 1; count *= 2; count /= 2; count %= 2; count",
    ));
    // -= requires int, duration or size targets
    assert_error(
        "actor P { state s = \"\"; on f { s -= 1 } }",
        "T005",
        "'-=' requires int, duration or size",
    );
    // += works for strings and bytes too
    checked("actor P { state s = \"a\"; on f { s += \"b\" } }");
    checked("actor P { state b = b\"a\"; on f { b += b\"b\" } }");
    // += rejects other types
    assert_error(
        "actor P { state b = true; on f { b += true } }",
        "T005",
        "'+=' requires int, duration, size, str or bytes",
    );
    assert_error(
        "actor P { state xs = [1]; on f { xs += 1 } }",
        "T005",
        "'+=' requires int, duration, size, str or bytes",
    );
    // compound values must be ints for arithmetic operators
    assert_error(
        "actor P { state n = 0; on f { n *= \"x\" } }",
        "T005",
        "expected int",
    );
}

#[test]
fn assignments_check_value_types_and_targets() {
    assert_error(
        "actor P { state n = 0; on f { n = \"x\" } }",
        "T005",
        "expected int",
    );
    assert_error(
        "actor P { state n = 0; on f { n = true } }",
        "T005",
        "expected int",
    );
    // cannot assign to unknown names
    assert_error(
        "actor P { state n = 0; on f { missing = 1 } }",
        "T006",
        "unknown name 'missing'",
    );
    // cannot assign to struct fields of non-struct state
    assert_error(
        "actor P { state n = 0; on f { n.x = 1 } }",
        "T019",
        "unknown field or non-struct target",
    );
    // unknown struct fields are rejected
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f { a.y = 1 } }",
        "T019",
        "unknown field or non-struct target",
    );
    // deep chains into scalar fields are rejected
    assert_error(
        "actor P { struct A { x: int } state a = A { x: 1 }; on f { a.x.y = 1 } }",
        "T019",
        "unknown field or non-struct target",
    );
}

// ---------------------------------------------------------------------------
// State declarations
// ---------------------------------------------------------------------------

#[test]
fn state_initializers_cannot_reference_later_states_or_themselves() {
    // states are visible to later state initializers
    checked("actor P { state a = 1; state b = a + 1; on read -> int => b }");
    // but not earlier ones
    assert_error(
        "actor P { state a = b + 1; state b = 1; on read -> int => a }",
        "T006",
        "unknown name 'b'",
    );
    // and not themselves
    assert_error(
        "actor P { state a = a + 1; on read -> int => a }",
        "T006",
        "unknown name 'a'",
    );
    // handler parameters are not visible in state initializers
    assert_error(
        "actor P { state a = value; on get(value: int) {} }",
        "T006",
        "unknown name 'value'",
    );
}

#[test]
fn state_type_annotations_are_enforced() {
    checked(
        "actor P { state a: int = 1; state b: str = \"x\"; state c: [int] = [1]; on read -> int => a }",
    );
    assert_error("actor P { state a: int = true }", "T005", "expected int");
    assert_error("actor P { state a: str = 1 }", "T005", "expected str");
    assert_error("actor P { state a: bool = \"x\" }", "T005", "expected bool");
    // unknown annotations produce resolution errors
    assert_error(
        "actor P { state a: missing = 1 }",
        "T002",
        "unknown type 'missing'",
    );
}

#[test]
fn state_cannot_store_req_capabilities() {
    assert_error(
        "actor P { state id: req = null; on ping {} }",
        "T018",
        "bare 'req' cannot be stored in actor state",
    );
    // req bindings also cannot flow into state through assignments
    assert_error(
        r#"
        actor P {
          state saved = 0
          on read -> int => 1
          on reply done(id: req, status: int, value: int) {
            saved = id
          }
        }
        "#,
        "T005",
        "expected int, found req",
    );
}
