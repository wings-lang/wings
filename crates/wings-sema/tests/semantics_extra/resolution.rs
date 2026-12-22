use super::*;

// ---------------------------------------------------------------------------
// Cross-actor struct sharing
// ---------------------------------------------------------------------------

#[test]
fn identically_shaped_local_structs_can_cross_actors() {
    checked(
        r#"
        actor W {
          struct Local { x: int }
          pub on take(v: Local) {}
        }
        actor P {
          struct Local { x: int }
          on start {
            let w = spawn W()
            w.tell(take(Local { x: 1 }))
          }
        }
        "#,
    );
    // nested struct fields are checked recursively
    assert_error(
        r#"
        actor W {
          struct Inner { x: int }
          struct Local { inner: Inner }
          pub on take(v: Local) {}
        }
        actor P {
          struct Inner { x: int, y: int }
          struct Local { inner: Inner }
          on start {
            let w = spawn W()
            w.tell(take(Local { inner: Inner { x: 1, y: 2 } }))
          }
        }
        "#,
        "T019",
        "shared top-level struct",
    );
}

// ---------------------------------------------------------------------------
// String interpolation
// ---------------------------------------------------------------------------

#[test]
fn interpolation_accepts_scalars_and_rejects_heap_values() {
    checked(r#"actor P { state n = 0; on f -> str => f"n={n},b={true},s={"x"}" }"#);
    assert_error(
        "actor P { state xs = [1]; on f -> str => f\"{xs}\" }",
        "T005",
        "interpolation supports",
    );
    assert_error(
        "actor P { state g: pid = null; on f -> str => f\"{g}\" }",
        "T005",
        "interpolation supports",
    );
    assert_error(
        "actor P { on f -> str => f\"{()}\" }",
        "T005",
        "interpolation supports",
    );
    assert_error(
        "actor P { struct A { x: int } on f -> str => f\"{A { x: 1 }}\" }",
        "T005",
        "interpolation supports",
    );
}

// ---------------------------------------------------------------------------
// Equality restrictions on heap references
// ---------------------------------------------------------------------------

#[test]
fn heap_values_cannot_be_compared_for_equality() {
    assert_error(&handler("[1] == [1]"), "T015", "cannot be compared");
    assert_error(&handler("[1] != [1]"), "T015", "cannot be compared");
    assert_error(
        "actor P { struct A { x: int } on f -> bool => A { x: 1 } == A { x: 1 } }",
        "T015",
        "cannot be compared",
    );
    assert_error(
        r#"actor P { state d = b"a"; on f -> bool => d == d }"#,
        "T015",
        "cannot be compared",
    );
    // but the type check still runs first for mismatched scalars
    assert_error(&handler("1 == \"x\""), "T005", "expected int");
}

// ---------------------------------------------------------------------------
// Duplicate and resolution rules
// ---------------------------------------------------------------------------

#[test]
fn handlers_and_states_share_no_namespace_with_functions() {
    // a handler and a state may share a name: they live in different namespaces
    checked(
        r#"
        actor P {
          state read = 0
          on read -> int => read
        }
        "#,
    );
    // duplicate handlers are rejected even across reply/one-way forms
    assert_error(
        "actor P { on ping {} on ping(n: int) {} }",
        "T004",
        "duplicate name 'ping'",
    );
    assert_error(
        "actor P { on ping {} on reply ping(id: req, res: Reply<int>) {} }",
        "T004",
        "duplicate name 'ping'",
    );
    // duplicate actors are rejected
    assert_error("actor P {} actor P {}", "T004", "duplicate name 'P'");
    // handler parameter duplicates
    assert_error(
        "actor P { on ping(x: int, x: int) {} }",
        "T004",
        "duplicate name 'x'",
    );
}

#[test]
fn state_names_are_isolated_between_actors() {
    checked(
        r#"
        actor A {
          state count = 1
          on read -> int => count
        }
        actor B {
          state count = 2
          on read -> int => count
        }
        "#,
    );
    // actors cannot reference each other's states
    assert_error(
        r#"
        actor A {
          state count = 1
        }
        actor B {
          on read -> int => count
        }
        "#,
        "T006",
        "unknown name 'count'",
    );
}

// ---------------------------------------------------------------------------
// Type resolution
// ---------------------------------------------------------------------------

#[test]
fn pid_type_annotations_resolve_known_actors() {
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          on start { w = spawn W() }
        }
        "#,
    );
    assert_error(
        "actor P { state w: pid<Missing>? = null }",
        "T002",
        "unknown actor 'Missing'",
    );
    // unit type annotations work
    checked("actor P { state u: () = (); on ping {} }");
}

// ---------------------------------------------------------------------------
// Analysis API surface
// ---------------------------------------------------------------------------

#[test]
fn actor_states_record_resolved_types_in_order() {
    let analysis = checked(
        r#"
        struct Info { x: int }
        actor P {
          state a = 1
          state b = "text"
          state c: [int] = [a]
          state d: pid? = null
          state e = Info { x: a }
          on read -> int => a
        }
        "#,
    );
    assert_eq!(analysis.actor_states.len(), 1);
    let states = &analysis.actor_states[0];
    assert_eq!(
        states,
        &vec![
            ("a".to_string(), Type::Int),
            ("b".to_string(), Type::String),
            ("c".to_string(), Type::List(Box::new(Type::Int))),
            ("d".to_string(), Type::Optional(Box::new(Type::Pid))),
            ("e".to_string(), Type::Struct("Info".to_string())),
        ]
    );
}

#[test]
fn target_actors_record_message_destinations() {
    let text = r#"
        actor W { pub on ping {} }
        actor P {
          on start {
            let w = spawn W()
            w.tell(ping)
            self.tell(ping)
          }
          on ping {}
        }
        "#;
    let analysis = checked(text);
    assert!(
        analysis.target_actors.values().any(|name| name == "W"),
        "{:?}",
        analysis.target_actors
    );
    assert!(
        analysis.target_actors.values().any(|name| name == "P"),
        "{:?}",
        analysis.target_actors
    );
    // spans point into the source
    for (_, span) in analysis.target_actors.keys() {
        assert!(text.get(span.start..span.end).is_some());
    }
}

#[test]
fn symbol_kinds_are_assigned_correctly() {
    let text = r#"
        struct Top { x: int }
        actor Worker {
          state count = 0
          fn helper(n: int) -> int => n
          on work(value: int) {
            let local = helper(value)
            count = local
          }
        }
        "#;
    let analysis = checked(text);
    let kinds: Vec<(&str, SymbolKind)> = analysis
        .symbols
        .iter()
        .map(|s| (s.name.as_str(), s.kind))
        .collect();
    assert!(kinds.contains(&("Top", SymbolKind::Struct)), "{kinds:?}");
    assert!(kinds.contains(&("Worker", SymbolKind::Actor)), "{kinds:?}");
    assert!(kinds.contains(&("count", SymbolKind::State)), "{kinds:?}");
    assert!(
        kinds.contains(&("helper", SymbolKind::Function)),
        "{kinds:?}"
    );
    assert!(kinds.contains(&("work", SymbolKind::Handler)), "{kinds:?}");
    assert!(
        kinds.contains(&("value", SymbolKind::Parameter)),
        "{kinds:?}"
    );
    assert!(kinds.contains(&("local", SymbolKind::Local)), "{kinds:?}");
}

#[test]
fn visible_symbols_include_actors_everywhere_and_scoped_locals() {
    let text = r#"actor P {
          state count = 0
          on work(value: int) {
            let local = value
            count = local
          }
        }"#;
    let analysis = checked(text);
    let inside = text.find("count = local").unwrap();
    let visible: Vec<&str> = analysis
        .visible_symbols(inside)
        .map(|s| s.name.as_str())
        .collect();
    assert!(visible.contains(&"P"), "{visible:?}");
    assert!(visible.contains(&"count"), "{visible:?}");
    assert!(visible.contains(&"value"), "{visible:?}");
    assert!(visible.contains(&"local"), "{visible:?}");
    // outside the handler body, locals are hidden but the actor remains
    let outside = text.find("state count").unwrap();
    let visible_out: Vec<&str> = analysis
        .visible_symbols(outside)
        .map(|s| s.name.as_str())
        .collect();
    assert!(visible_out.contains(&"P"), "{visible_out:?}");
    assert!(!visible_out.contains(&"local"), "{visible_out:?}");
    assert!(!visible_out.contains(&"value"), "{visible_out:?}");
}

#[test]
fn references_resolve_names_to_their_definitions() {
    let text = r#"actor P {
          state count = 0
          on inc(by: int) {
            count += by
          }
          on read -> int => count
        }"#;
    let analysis = checked(text);
    // every reference to `count` resolves to the state symbol
    let state_sym = analysis
        .symbols
        .iter()
        .position(|s| s.name == "count" && s.kind == SymbolKind::State)
        .unwrap();
    let count_refs: Vec<_> = analysis
        .references
        .iter()
        .filter(|r| r.symbol == state_sym)
        .collect();
    assert!(count_refs.len() >= 2, "{count_refs:?}");
    for reference in count_refs {
        assert_eq!(&text[reference.span.start..reference.span.end], "count");
    }
    // parameter references resolve to the parameter symbol, not the state
    let param_sym = analysis
        .symbols
        .iter()
        .position(|s| s.name == "by" && s.kind == SymbolKind::Parameter)
        .unwrap();
    let use_site = text.rfind("by").unwrap();
    assert!(
        analysis
            .references
            .iter()
            .any(|r| r.symbol == param_sym && r.span.start == use_site),
        "{:?}",
        analysis.references
    );
}

#[test]
fn type_display_covers_remaining_variants() {
    assert_eq!(Type::Struct("Pair".into()).to_string(), "Pair");
    assert_eq!(Type::ActorPid("Worker".into()).to_string(), "pid<Worker>");
    assert_eq!(Type::Null.to_string(), "null");
    assert_eq!(
        Type::Function {
            parameters: vec![("x".into(), Type::Int)],
            result: Box::new(Type::Bool),
        }
        .to_string(),
        "(x: int) -> bool"
    );
    assert_eq!(
        Type::Function {
            parameters: vec![],
            result: Box::new(Type::Unit),
        }
        .to_string(),
        "() -> ()"
    );
}
