use super::*;

// ---------------------------------------------------------------- state shapes

#[test]
fn single_state_actor_passes_state_directly_without_record_wrapping() {
    let program = lower_ok(
        r#"
        actor P {
            state count = 0
            on get -> int { count }
        }
        "#,
    );
    assert_eq!(program.state, ValueType::Int);
    assert!(program.schemas.records.is_empty());
    let function = &handler(&program, "get").function;
    assert!(matches!(op_at(function, 0), Operation::State));
    assert_eq!(function.instructions[0].ty, ValueType::Int);
    // A read-only handler passes the incoming state back unchanged.
    assert_eq!(function.state, 0);
}

#[test]
fn multi_state_actor_collects_fields_into_state_record() {
    let program = lower_ok(
        r#"
        actor P {
            struct Inner { x: int }
            state count = 0
            state label = "init"
            on bump {
                count += 1
            }
        }
        "#,
    );
    assert_eq!(program.schemas.records.len(), 2);
    assert_eq!(program.schemas.records[0].name, "Inner");
    assert_eq!(program.schemas.records[1].name, "$State");
    assert_eq!(
        program.schemas.records[1].fields,
        vec![
            ("count".to_string(), ValueType::Int),
            ("label".to_string(), ValueType::StringRef),
        ]
    );
    assert_eq!(program.state, ValueType::RecordRef(1));
    // The initializer builds the $State record from the two field defaults.
    let init = &program.initializer;
    assert_eq!(
        count(init, |op| matches!(op, Operation::RecordNew { .. })),
        1
    );
    // The mutating handler unpacks both fields before the body.
    let bump = &handler(&program, "bump").function;
    assert!(matches!(op_at(bump, 0), Operation::State));
    let fields = positions(bump, |op| matches!(op, Operation::RecordField { .. }));
    assert!(fields.len() >= 2);
    assert_eq!(function_state_schema(&program, bump), Some(1));
}

fn function_state_schema(program: &Program, function: &Function) -> Option<u16> {
    match op_at(function, function.state) {
        Operation::RecordNew { schema, .. } => Some(*schema),
        Operation::State => {
            if let ValueType::RecordRef(schema) = program.state {
                Some(schema)
            } else {
                None
            }
        }
        _ => None,
    }
}

#[test]
fn read_only_multi_state_handler_reuses_incoming_state_without_rebuild() {
    let program = lower_ok(
        r#"
        actor P {
            state count = 0
            state label = "init"
            on read -> int { count }
        }
        "#,
    );
    let function = &handler(&program, "read").function;
    assert_eq!(
        count(function, |op| matches!(op, Operation::RecordNew { .. })),
        0
    );
    assert_eq!(function.state, 0);
}

#[test]
fn partially_updated_multi_state_rebuilds_state_record_once() {
    let program = lower_ok(
        r#"
        actor P {
            state count = 0
            state label = "init"
            on bump {
                count += 1
            }
        }
        "#,
    );
    let function = &handler(&program, "bump").function;
    let news = positions(function, |op| matches!(op, Operation::RecordNew { .. }));
    assert_eq!(news.len(), 1);
    let Operation::RecordNew { schema, arguments } = op_at(function, news[0]) else {
        unreachable!()
    };
    assert_eq!(*schema, 0, "$State is the only record so it takes schema 0");
    assert_eq!(arguments.len(), 2);
    assert_eq!(function.state, news[0]);
}

#[test]
fn stateless_actor_uses_unit_state() {
    let program = lower_ok(
        r#"
        actor P {
            on ping {}
        }
        "#,
    );
    assert_eq!(program.state, ValueType::Unit);
    let function = &handler(&program, "ping").function;
    assert_eq!(function.instructions[0].ty, ValueType::Unit);
    assert!(matches!(op_at(function, 0), Operation::State));
}

#[test]
fn initializer_supports_control_flow_in_state_defaults() {
    let program = lower_ok(
        r#"
        actor P {
            state count = if true { 7 } else { 1 }
            on get -> int { count }
        }
        "#,
    );
    let init = &program.initializer;
    assert_eq!(count(init, |op| matches!(op, Operation::If(_))), 1);
    assert_eq!(count(init, |op| matches!(op, Operation::EndIf(_))), 1);
    assert!(
        init.instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(7)))
    );
    program.validate().unwrap();
}

#[test]
fn initializer_can_call_actor_functions_for_state_defaults() {
    let program = lower_ok(
        r#"
        actor P {
            fn base() -> int => 5
            state count = base() * 2
            on get -> int { count }
        }
        "#,
    );
    let init = &program.initializer;
    assert_eq!(count(init, |op| matches!(op, Operation::Call { .. })), 1);
}

// ---------------------------------------------------------------- handler shapes

#[test]
fn one_way_handlers_have_no_reply_type_and_reply_handlers_do() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on cast(v: int) { n = v }
            on query -> int { n }
            on unit_query -> () { () }
        }
        "#,
    );
    assert_eq!(handler(&program, "cast").reply, None);
    assert_eq!(handler(&program, "query").reply, Some(ValueType::Int));
    assert_eq!(handler(&program, "unit_query").reply, Some(ValueType::Unit));
}

#[test]
fn handler_arguments_lower_in_parameter_order() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t(a: int, text: str, flag: bool, xs: [int], raw: bytes) -> int {
                a + text.len() + match xs { [h, .._] => h, [] => 0 } + raw.len()
            }
        }
        "#,
    );
    assert_eq!(program.schemas.lists, vec![ValueType::Int]);
    let t = handler(&program, "t");
    assert_eq!(
        t.parameters,
        vec![
            ("a".to_string(), ValueType::Int),
            ("text".to_string(), ValueType::StringRef),
            ("flag".to_string(), ValueType::Bool),
            ("xs".to_string(), ValueType::ListRef(0)),
            ("raw".to_string(), ValueType::BytesRef),
        ]
    );
    let function = &t.function;
    for index in 0..5 {
        assert!(
            positions(
                function,
                |op| matches!(op, Operation::Argument(i) if *i == index)
            )
            .len()
                == 1,
            "missing Argument({index})"
        );
    }
}

#[test]
fn record_reply_type_is_preserved_in_handler_metadata() {
    let program = lower_ok(
        r#"
        actor P {
            struct Answer { value: int }
            state n = 0
            on query -> Answer { Answer { value: n } }
        }
        "#,
    );
    let query = handler(&program, "query");
    assert_eq!(query.reply, Some(ValueType::RecordRef(0)));
}

// ---------------------------------------------------------------- applications

#[test]
fn lower_app_produces_one_program_per_actor_with_external_metadata() {
    let source = r#"
        actor Worker {
            state n = 0
            pub on compute(v: int) -> int { v * 2 }
        }
        actor Main {
            state done = 0
            on reply finished(id: req, res: Reply<int>) {
                match res {
                    Reply::Ok(value) => { done = value }
                    _ => {}
                }
            }
            on boot {
                let worker = spawn Worker()
                let _pending = worker.ask(compute(21), timeout: 1s, then: finished)
            }
        }
    "#;
    let programs = lower_app(&check(source)).unwrap();
    assert_eq!(programs.len(), 2);
    assert_eq!(programs[0].name, "Worker");
    assert_eq!(programs[1].name, "Main");
    for program in &programs {
        program.validate().unwrap();
        assert_eq!(program.external_actors.len(), 2);
    }
    let main = &programs[1];
    let boot = &handler(main, "boot").function;
    // Cross-actor spawn uses ActorTarget::External rather than ActorTarget::Local.
    let spawns = positions(boot, |op| {
        matches!(
            op,
            Operation::Spawn {
                target: ActorTarget::External(_),
                ..
            }
        )
    });
    assert_eq!(spawns.len(), 1);
    let Operation::Spawn {
        target: ActorTarget::External(actor),
        ..
    } = op_at(boot, spawns[0])
    else {
        unreachable!()
    };
    assert_eq!(*actor, 0, "Worker precedes Main in the actor table");
    let requests = positions(boot, |op| {
        matches!(
            op,
            Operation::Request {
                target: PidTarget::External { .. },
                ..
            }
        )
    });
    assert_eq!(requests.len(), 1);
    let Operation::Request {
        target: PidTarget::External {
            actor: request_actor,
            ..
        },
        handler: request_handler,
        ..
    } = op_at(boot, requests[0])
    else {
        unreachable!()
    };
    assert_eq!(*request_actor, 0);
    assert_eq!(*request_handler, 0, "compute is Worker's first handler");
}

#[test]
fn lower_app_cross_actor_sends_use_send_actor_and_send_after_actor() {
    let source = r#"
        actor Target {
            state n = 0
            pub on add(v: int) { n += v }
        }
        actor Source {
            state n = 0
            on boot {
                let target = spawn Target()
                target.tell(add(1))
                target.send_after(100ms, add(2))
            }
        }
    "#;
    let programs = lower_app(&check(source)).unwrap();
    let boot = &handler(&programs[1], "boot").function;
    assert_eq!(
        count(boot, |op| matches!(
            op,
            Operation::Send {
                target: SendTarget::Pid(PidTarget::External { .. }),
                ..
            }
        )),
        1
    );
    assert_eq!(
        count(boot, |op| matches!(
            op,
            Operation::SendAfter {
                target: SendTarget::Pid(PidTarget::External { .. }),
                ..
            }
        )),
        1
    );
}

#[test]
fn lower_app_self_spawn_within_bundle_still_uses_spawn_self() {
    let source = r#"
        actor Other {
            state n = 0
            on ping {}
        }
        actor Main {
            state n = 0
            on boot {
                let copy = spawn Main()
                let _ = copy
            }
        }
    "#;
    let programs = lower_app(&check(source)).unwrap();
    let boot = &handler(&programs[1], "boot").function;
    assert_eq!(
        count(boot, |op| matches!(
            op,
            Operation::Spawn {
                target: ActorTarget::Local,
                ..
            }
        )),
        1
    );
    assert_eq!(
        count(boot, |op| matches!(
            op,
            Operation::Spawn {
                target: ActorTarget::External(_),
                ..
            }
        )),
        0
    );
}

#[test]
fn lower_app_rejects_actor_counts_outside_one_to_thirty_two() {
    assert!(lower_app(&check("")).unwrap_err().contains("1..=32 actors"));
    let actors: String = (0..33)
        .map(|index| format!("actor A{index} {{ on x {{}} }}\n"))
        .collect();
    let analysis = check(&actors);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    assert!(lower_app(&analysis).unwrap_err().contains("1..=32 actors"));
}
