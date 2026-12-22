use super::*;

// ---------------------------------------------------------------------------
// Pid typing and nullability
// ---------------------------------------------------------------------------

#[test]
fn pid_type_assignability_follows_actor_relationships() {
    // typed pids assign into plain pid bindings
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state generic: pid? = null
          on start {
            let w = spawn W()
            generic = w
          }
        }
        "#,
    );
    // self assigns into a pid<ThisActor>? binding
    checked(
        r#"
        actor P {
          state me: pid<P>? = null
          on start {
            me = self
          }
        }
        "#,
    );
    // typed pids do not assign into differently typed bindings
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          state x: pid<X>? = null
          on start {
            x = spawn W()
          }
        }
        "#,
        "T005",
        "expected pid<X>?",
    );
    // null assigns into any optional pid type
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          state g: pid? = null
          on start {
            w = null
            g = null
          }
        }
        "#,
    );
}

#[test]
fn pid_comparisons_allow_null_and_matching_types() {
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          state g: pid? = null
          on start -> bool {
            let a = w == null
            let b = null == w
            let c = g == null
            let d = w != null
            a && b && c && d
          }
        }
        "#,
    );
    // comparing pid values with scalars is rejected
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => g == 1 }",
        "T005",
        "cannot compare pid? with int",
    );
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => 1 == g }",
        "T005",
        "cannot compare int with pid?",
    );
}

#[test]
fn is_null_method_is_removed_in_favor_of_null_comparison() {
    checked(
        "actor W { on ping {} } actor P { state w: pid<W>? = null; state g: pid? = null; on probe -> bool => w == null || g != null }",
    );
    assert_error(
        "actor P { state g: pid? = null; on probe -> bool => g.is_null() }",
        "T012",
        "unknown method 'is_null'",
    );
    assert_error(
        &handler("count.is_null()"),
        "T012",
        "unknown method 'is_null'",
    );
}

#[test]
fn typed_pids_route_messages_to_their_actor() {
    // sending to a typed pid validates against that actor's handlers
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn W()
            w.tell(missing)
          }
        }
        "#,
        "T018",
        "unknown message handler 'missing'",
    );
    // handlers of the current actor are not visible on other actors
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          on start {
            let w = spawn W()
            w.tell(start)
          }
        }
        "#,
        "T018",
        "unknown message handler 'start'",
    );
    // argument types are validated cross-actor
    assert_error(
        r#"
        actor W { pub on take(n: int) {} }
        actor P {
          on start {
            let w = spawn W()
            w.tell(take("x"))
          }
        }
        "#,
        "T005",
        "expected int",
    );
}

#[test]
fn wildcard_state_bindings_are_rejected() {
    assert_error(
        r#"
        actor P {
          state _ = 0
          on ping {}
        }
        "#,
        "T004",
        "state bindings cannot use the wildcard '_'",
    );
    assert_error(
        r#"
        actor P {
          state a = 1
          state _ = a + 1
          on ping {}
        }
        "#,
        "T004",
        "state bindings cannot use the wildcard '_'",
    );
    // wildcard parameters stay legal: they simply discard their argument
    checked(
        r#"
        actor P {
          fn take(_: int, x: int) -> int => x
          on ping(_: int, _: bool) { let _ = take(1, 2) }
          on reply done(_: req, value: Reply<int>) {}
        }
        "#,
    );
}

#[test]
fn state_initializers_may_read_but_never_assign_state() {
    // reading earlier states is legal
    checked(
        r#"
        actor P {
          state a = 1
          state b = if a > 0 { a + 1 } else { 3 }
          state c = b * 2
          on ping -> int => c
        }
        "#,
    );
    // assigning a state inside an initializer is rejected: the lowering
    // captures each initializer's value once, so the mutation would be
    // silently dropped
    assert_error(
        r#"
        actor P {
          state a = 1
          state b = if a > 0 { a = 2; a } else { 3 }
          on ping {}
        }
        "#,
        "T008",
        "state initializers cannot assign state bindings",
    );
    assert_error(
        r#"
        actor P {
          struct Pair { x: int }
          state a = Pair { x: 0 }
          state b = if true { a.x = 2; 1 } else { 3 }
          on ping {}
        }
        "#,
        "T008",
        "state initializers cannot assign state bindings",
    );
}

#[test]
fn bare_pids_cannot_be_messaged_or_narrowed() {
    // self and spawn P() carry the current actor's typed pid, so sending to
    // them or storing them in `pid<Self>` bindings is accepted
    checked(
        r#"
        actor P {
          state me: pid<P>? = null
          on start {
            me = self
            let child = spawn P()
            child.tell(ping)
            self.tell(ping)
          }
          pub on ping {}
        }
        "#,
    );
    // a bare pid cannot be narrowed into a typed binding, not even the
    // current actor's: it carries no actor evidence
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          state mine: pid<P>? = null
          on attach(owner: pid) {
            mine = owner
          }
        }
        "#,
        "T005",
        "expected pid<P>?, found pid",
    );
    // messaging a bare pid is rejected for send, send_after and ask alike
    assert_error(
        r#"
        actor W { on ping {} }
        actor P {
          on forward(target: pid) {
            target.tell(ping)
          }
          on ping {}
        }
        "#,
        "T018",
        "cannot send to a bare 'pid'",
    );
    assert_error(
        r#"
        actor P {
          on forward(target: pid) {
            target.send_after(10ms, ping)
          }
          on ping {}
        }
        "#,
        "T018",
        "cannot schedule a message to a bare 'pid'",
    );
    assert_error(
        r#"
        actor P {
          on forward(target: pid) {
            let id = target.ask(read, timeout: 10ms, then: done)
          }
          on read -> int => 1
          on reply done(id: req, res: Reply<int>) {}
        }
        "#,
        "T018",
        "cannot send a request to a bare 'pid'",
    );
    // ...but storing, comparing and monitoring a bare pid stays legal
    checked(
        r#"
        actor P {
          state saved: pid? = null
          on track(target: pid) {
            saved = target
            target.monitor(on_down)
            if saved == target {}
          }
          on down on_down(dead: pid, reason: ExitReason) {}
        }
        "#,
    );
}

#[test]
fn pid_equality_is_symmetric_across_directions() {
    // a typed pid and a bare pid compare in either order
    checked(
        r#"
        actor W { on ping {} }
        actor P {
          state w: pid<W>? = null
          state g: pid? = null
          on probe -> bool => w == g || g == w || w != g || g != w
        }
        "#,
    );
    // mismatched scalar operands error identically in both directions
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => g == 1 }",
        "T005",
        "cannot compare pid? with int",
    );
    assert_error(
        "actor P { state g: pid? = null; on f -> bool => 1 == g }",
        "T005",
        "cannot compare int with pid?",
    );
    // pids of different actors never overlap and are rejected either way
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          state w: pid<W>? = null
          state x: pid<X>? = null
          on probe -> bool => w == x
        }
        "#,
        "T005",
        "cannot compare pid<W>? with pid<X>?",
    );
    assert_error(
        r#"
        actor W { on ping {} }
        actor X { on ping {} }
        actor P {
          state w: pid<W>? = null
          state x: pid<X>? = null
          on probe -> bool => x == w
        }
        "#,
        "T005",
        "cannot compare pid<X>? with pid<W>?",
    );
}
