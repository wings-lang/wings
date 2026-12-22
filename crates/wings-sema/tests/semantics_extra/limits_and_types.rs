use super::*;

// ---------------------------------------------------------------------------
// Misc multi-actor behaviour
// ---------------------------------------------------------------------------

#[test]
fn spawn_references_resolve_to_actor_symbols() {
    let text = r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn W()
          }
        }
        "#;
    let analysis = checked(text);
    let actor_sym = analysis
        .symbols
        .iter()
        .position(|s| s.name == "W" && s.kind == SymbolKind::Actor)
        .unwrap();
    let use_site = text.find("spawn W()").unwrap() + "spawn ".len();
    assert!(
        analysis
            .references
            .iter()
            .any(|r| r.symbol == actor_sym && r.span.start == use_site),
        "{:?}",
        analysis.references
    );
}

#[test]
fn empty_actors_and_zero_state_programs_are_valid() {
    assert_clean("actor P {}");
    assert_clean("actor P { on ping {} }");
    assert_clean("");
    assert_clean("struct Only { x: int }");
}

#[test]
fn self_sends_from_bare_pids_target_the_current_actor() {
    // bare pids (spawn P()) route to the current actor's handlers
    checked(
        r#"
        actor P {
          on start {
            let child = spawn P()
            child.tell(ping)
          }
          pub on ping {}
        }
        "#,
    );
    // and unknown handlers on bare pids resolve against the current actor
    assert_error(
        r#"
        actor P {
          on start {
            let child = spawn P()
            child.tell(missing)
          }
          on ping {}
        }
        "#,
        "T018",
        "unknown message handler 'missing'",
    );
}

#[test]
fn interpolation_and_concatenation_work_in_state_defaults() {
    checked(
        r#"
        actor P {
          state label = "a" + "b"
          state full = f"{label}!"
          on read -> str => full
        }
        "#,
    );
}

#[test]
fn diagnostics_report_valid_spans_for_expression_errors() {
    let text = "actor P { state n = 0; on get -> int { true } }";
    let analysis = analyze(text);
    assert!(!analysis.diagnostics.is_empty());
    let diagnostic = &analysis.diagnostics[0];
    assert_eq!(diagnostic.code, "T005");
    assert_eq!(&text[diagnostic.span.start..diagnostic.span.end], "true");
}

#[test]
fn null_literal_compares_with_itself_and_pids() {
    checked("actor P { on f -> bool => null == null }");
    checked("actor P { on f -> bool => null != null }");
}

#[test]
fn top_level_struct_count_is_bounded() {
    // 32 top-level structs are accepted
    let decls = (0..32)
        .map(|i| format!("struct S{i} {{ x: int }}\n"))
        .collect::<String>();
    checked(&format!("{decls} actor P {{ on ping {{}} }}"));
    // 33 top-level structs exceed the schema budget
    let decls = (0..33)
        .map(|i| format!("struct S{i} {{ x: int }}\n"))
        .collect::<String>();
    assert_error(
        &format!("{decls} actor P {{ on ping {{}} }}"),
        "T019",
        "top-level struct count exceeds 32",
    );
}

#[test]
fn single_oversized_message_struct_parameter_should_be_rejected() {
    let fields_inner = (0..8)
        .map(|i| format!("f{i}: int"))
        .collect::<Vec<_>>()
        .join(", ");
    let outer8 = format!(
        "struct Inner {{ {fields_inner} }} struct Outer8 {{ {} }}",
        (0..8)
            .map(|i| format!("i{i}: Inner"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    assert_error(
        &format!("{outer8} actor P {{ on take(v: Outer8) {{}} }}"),
        "T016",
        "exceeds 64 total nodes",
    );
}

#[test]
fn long_flat_binary_chain_analyzes_cleanly_on_small_thread_stack() {
    // 180 terms stay under the 256-node parser budget while producing a deep
    // left-leaning Binary AST; analysis must not overflow a 2 MiB worker stack.
    let expr = vec!["1"; 180].join(" + ");
    let source = format!("actor P {{ on sum -> int => {expr} }}");
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            checked(&source);
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deeply_nested_postfix_chain_hits_sema_depth_guard_on_small_stack() {
    // Field chains bypass the parser's recursive expression_depth counter;
    // sema must reject deep nesting with T021 rather than overflowing the stack.
    let chain = format!("s{}", ".next".repeat(80));
    let source =
        format!("actor P {{ struct Node {{ next: int }} on f(s: Node) -> int => {chain} }}");
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            assert_error(&source, "T021", "64-level analysis limit");
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn branch_join_is_symmetric_for_typed_and_bare_pid() {
    let source = r#"
        actor A {
            on pick(cond: bool, a: pid<A>, p: pid) -> pid {
                let first: pid = if cond { a } else { p }
                let second: pid = if cond { p } else { a }
                if cond { first } else { second }
            }
        }
    "#;
    let analysis = wings_sema::analyze(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn long_else_if_chain_exceeding_64_branches_does_not_trip_depth_limit() {
    let mut source = String::from("actor P { on pick(n: int) -> int { if n == 0 { 0 }");
    for i in 1..70 {
        source.push_str(&format!(" else if n == {i} {{ {i} }}"));
    }
    source.push_str(" else { -1 } } }");
    let analysis = wings_sema::analyze(&source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn interpolated_bytes_literal_parses_cleanly() {
    let analysis = wings_sema::analyze(r#"actor P { on f -> str => f"{b"${".len()}" }"#);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn unit_blocks_require_explicit_discard_of_request_results() {
    for source in [
        r#"actor P {
            on read -> int => 1
            on reply done(id: req, res: Reply<int>) {}
            on go(a: bool, b: bool) {
                if a { self.ask(read, timeout: 10ms, then: done); } else if b { () }
            }
        }"#,
        r#"actor P {
            on read -> int => 1
            on reply done(id: req, res: Reply<int>) {}
            on go(a: bool, b: bool) {
                if a { () } else if b { self.ask(read, timeout: 10ms, then: done); }
            }
        }"#,
    ] {
        checked(source);
        assert_error(
            &source.replace("then: done);", "then: done)"),
            "T005",
            "expected (), found req",
        );
    }
    assert_error(
        "actor P { on go(a: bool, b: bool) { if a { 1 } else if b { () } } }",
        "T005",
        "expected (), found int",
    );
}

#[test]
fn fail_has_bottom_type_never_in_value_positions() {
    checked(
        r#"
        actor P {
          state count = 0

          fn checked_div(a: int, b: int) -> int {
            if b == 0 {
              fail("divide by zero")
            } else {
              a / b
            }
          }

          on pick(flag: bool, n: int) -> str {
            let x: int = if flag { n } else { fail("missing n") }
            let msg = match x {
              0 => fail("zero"),
              1 => "one",
              _ => fail(),
            }
            if n < 0 {
              fail("negative")
            }
            count = if flag { count + x } else { fail("nope") }
            msg
          }

          on always_fail -> int {
            fail("always")
          }
        }
        "#,
    );
    assert_error(
        "actor P { state x = fail(\"bad\") on ping {} }",
        "T002",
        "cannot infer state type",
    );
    assert_error(
        "actor P { on ping { fail(123) } }",
        "T005",
        "expected str, found int",
    );
}

#[test]
fn enum_declarations_construction_and_exhaustive_match() {
    checked(
        r#"
        enum JobOutcome {
          Done(str),
          Retry(after_ms: int, label: str),
          Idle,
        }

        struct Envelope {
          id: int,
          outcome: JobOutcome,
        }

        actor Worker {
          state current: JobOutcome = JobOutcome::Idle

          on set_done(text: str) -> JobOutcome {
            current = JobOutcome::Done(text)
            current
          }

          on set_retry(after_ms: int, label: str) -> str {
            current = JobOutcome::Retry(after_ms: after_ms, label)
            match current {
              JobOutcome::Idle => "idle",
              JobOutcome::Done(msg) => msg,
              JobOutcome::Retry(after_ms: ms, label: tag) => f"{tag}:{ms}",
            }
          }

          on describe(env: Envelope) -> str {
            match env.outcome {
              JobOutcome::Idle => "idle",
              JobOutcome::Done(_) => "done",
              JobOutcome::Retry(ms, _) => f"retry:{ms}",
            }
          }
        }
        "#,
    );

    // Non-exhaustive enum match is rejected
    assert_error(
        r#"
        enum Color { Red, Green, Blue }
        actor P {
          on pick(c: Color) -> int {
            match c {
              Color::Red => 1,
              Color::Green => 2,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive match",
    );

    // Unreachable arm after all enum variants covered
    assert_error(
        r#"
        enum Toggle { On, Off }
        actor P {
          on pick(t: Toggle) -> int {
            match t {
              Toggle::On => 1,
              Toggle::Off => 0,
              _ => 2,
            }
          }
        }
        "#,
        "T005",
        "unreachable match arm",
    );

    // Empty enum rejected
    assert_error(
        "enum Empty {} actor P { on ping {} }",
        "T019",
        "at least one variant",
    );

    // Request capability inside enum rejected
    assert_error(
        "enum Bad { Hold(req) } actor P { on ping {} }",
        "T019",
        "request capabilities (req) cannot be stored in enum variants",
    );
}

#[test]
fn optional_types_if_let_coalesce_and_match_binding() {
    checked(
        r#"
        struct User { name: str, age: int? }

        actor Worker { pub on ping {} }

        actor OptionalDemo {
          state worker: pid<Worker>? = null
          state cached: str? = null
          state count: int? = null

          on test_all(flag: bool) -> str {
            let n: int? = if flag { 42 } else { null }
            let resolved: int = n ?? 0
            let chained: int = count ?? n ?? fail("missing")
            if let w = worker {
              w.tell(ping)
            }
            let u = User { name: "ada", age: resolved }
            let label = match cached {
              null => u.name,
              s => s,
            }
            if let a = u.age {
              f"{label}:{a + chained}"
            } else {
              label
            }
          }
        }
        "#,
    );

    // Non-null pid rejects null
    assert_error(
        "actor P { state p: pid = null on ping {} }",
        "T005",
        "expected pid, found null",
    );
    // Nested optional T?? is rejected
    assert_error(
        "actor P { state x: int?? = null on ping {} }",
        "T002",
        "nested optional types 'T??' are not supported",
    );
    // Coalesce requires optional LHS
    assert_error(
        "actor P { on f(x: int) -> int => x ?? 0 }",
        "T005",
        "'??' requires an optional type 'T?'",
    );
    // if let requires optional value
    assert_error(
        "actor P { on f(x: int) -> int { if let y = x { y } else { 0 } } }",
        "T005",
        "'if let' requires an optional type 'T?'",
    );
}

#[test]
fn typed_reply_and_exit_reason_exhaustive_matching() {
    checked(
        r#"
        actor Worker {
          pub on work(x: int) -> str => f"v={x}"
        }

        actor Supervisor {
          state last = "init"

          on go {
            let w = spawn Worker()
            w.monitor(on_down)
            w.ask(work(7), timeout: 100ms, then: on_done);
          }

          on reply on_done(id: req, res: Reply<str>) {
            last = match res {
              Reply::Ok(text) => text,
              Reply::Timeout => "timeout",
              Reply::Dead => "dead",
              Reply::Cancelled => "cancelled",
              Reply::Failed(reason) => match reason {
                ExitReason::Normal => "normal",
                ExitReason::Fault(msg) => f"fault:{msg}",
                ExitReason::OutOfMemory => "oom",
                ExitReason::BudgetExceeded => "budget",
                ExitReason::Killed => "killed",
              },
            }
          }

          on down on_down(dead: pid<Worker>, reason: ExitReason) {
            match reason {
              ExitReason::Normal => {}
              ExitReason::Fault(msg) => { last = msg }
              ExitReason::OutOfMemory => { last = "oom" }
              ExitReason::BudgetExceeded => { last = "budget" }
              ExitReason::Killed => { last = "killed" }
            }
          }
        }
        "#,
    );

    // Non-exhaustive Reply<T> match rejected
    assert_error(
        r#"
        actor P {
          on reply done(id: req, res: Reply<int>) {
            let _ = match res {
              Reply::Ok(v) => v,
              Reply::Timeout => 0,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive match",
    );

    // Non-exhaustive ExitReason match rejected
    assert_error(
        r#"
        actor P {
          on down(dead: pid, reason: ExitReason) {
            let _ = match reason {
              ExitReason::Normal => 0,
              ExitReason::Fault(_) => 1,
            }
          }
        }
        "#,
        "T005",
        "non-exhaustive match",
    );
}
