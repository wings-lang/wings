use super::*;

// ---------------------------------------------------------------- actors & messaging

#[test]
fn null_self_and_spawn_lower_to_pid_operations() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t -> int {
                let absent: pid? = null
                let mine = self
                let child = spawn P()
                let named = spawn P()
                if absent == null { 1 } else { 2 }
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert!(count(function, |op| matches!(op, Operation::NullPid)) >= 2);
    assert_eq!(count(function, |op| matches!(op, Operation::SelfPid)), 1);
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Spawn {
                target: ActorTarget::Local,
                ..
            }
        )),
        2
    );
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Spawn {
                target: ActorTarget::External(_),
                ..
            }
        )),
        0
    );
    // is_null lowers to an equality compare against a fresh null pid.
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::Compare(Comparison::Equal, _, _)
        )),
        1
    );
}

#[test]
fn send_to_self_uses_send_self_while_send_to_pid_uses_send() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            pub on add(v: int) { n += v }
            on t {
                self.tell(add(1))
                let child = spawn P()
                child.tell(add(2))
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let self_sends = positions(function, |op| {
        matches!(
            op,
            Operation::Send {
                target: SendTarget::SelfActor,
                ..
            }
        )
    });
    let sends = positions(function, |op| {
        matches!(
            op,
            Operation::Send {
                target: SendTarget::Pid(PidTarget::Local(_)),
                ..
            }
        )
    });
    assert_eq!(self_sends.len(), 1);
    assert_eq!(sends.len(), 1);
    let Operation::Send {
        handler: self_handler,
        ..
    } = op_at(function, self_sends[0])
    else {
        unreachable!()
    };
    let Operation::Send {
        handler: send_handler,
        ..
    } = op_at(function, sends[0])
    else {
        unreachable!()
    };
    // Both target the `add` handler at index 0.
    assert_eq!(*self_handler, 0);
    assert_eq!(*send_handler, 0);
}

#[test]
fn send_after_to_self_lowers_to_send_after_self_with_delay() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on tick(v: int) { n += v }
            on t {
                self.send_after(250ms, tick(3))
                let _t = self.send_after(1ms, tick(1))
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let timers = positions(function, |op| {
        matches!(
            op,
            Operation::SendAfter {
                target: SendTarget::SelfActor,
                ..
            }
        )
    });
    assert_eq!(timers.len(), 2);
    let Operation::SendAfter { delay, .. } = op_at(function, timers[0]) else {
        unreachable!()
    };
    assert!(matches!(op_at(function, *delay), Operation::Constant(250)));
}

#[test]
fn send_after_to_spawned_pid_lowers_to_send_after() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            pub on tick(v: int) { n += v }
            on t {
                let child = spawn P()
                child.send_after(50ms, tick(9))
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::SendAfter {
                target: SendTarget::Pid(PidTarget::Local(_)),
                ..
            }
        )),
        1
    );
    assert_eq!(
        count(function, |op| matches!(
            op,
            Operation::SendAfter {
                target: SendTarget::SelfActor,
                ..
            }
        )),
        0
    );
}

#[test]
fn ask_lowers_to_request_with_linked_completion_callback() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            pub on compute(v: int) -> int { v * 2 }
            on reply done(id: req, res: Reply<int>) {
                match res {
                    Reply::Ok(value) => { n = value }
                    _ => {}
                }
            }
            on t {
                let child = spawn P()
                let pending = child.ask(compute(21), timeout: 1s, then: done)
                pending.cancel()
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let requests = positions(function, |op| {
        matches!(
            op,
            Operation::Request {
                target: PidTarget::Local(_),
                ..
            }
        )
    });
    assert_eq!(requests.len(), 1);
    let Operation::Request {
        handler: request_handler,
        callback,
        timeout,
        ..
    } = op_at(function, requests[0])
    else {
        unreachable!()
    };
    // Handler order: compute (0), done (1), t (2).
    assert_eq!(*request_handler, 0);
    assert_eq!(*callback, 1);
    assert!(matches!(
        op_at(function, *timeout),
        Operation::Constant(1000)
    ));
    assert_eq!(
        count(function, |op| matches!(op, Operation::CancelRequest(_))),
        1
    );
    let done = handler(&program, "done");
    // Every `HandlerKind::Reply` records its explicit completion type.
    assert_eq!(done.completion, Some(ValueType::Int));
    assert_eq!(done.completion_reply(), Some(ValueType::Int));
    assert_eq!(done.reply, None);
}

#[test]
fn record_typed_completion_is_recorded_in_handler_metadata() {
    let program = lower_ok(
        r#"
        actor P {
            struct Outcome { value: int }
            state n = 0
            on compute(v: int) -> Outcome { Outcome { value: v } }
            on reply done(id: req, res: Reply<Outcome>) {
                match res {
                    Reply::Ok(result) => { n = result.value }
                    _ => {}
                }
            }
            on t {
                let _p = self.ask(compute(1), timeout: 1s, then: done)
            }
        }
        "#,
    );
    let done = handler(&program, "done");
    assert_eq!(done.completion, Some(ValueType::RecordRef(0)));
    assert!(done.is_completion());
}

#[test]
fn monitor_lowers_to_monitor_operation_with_handler_index() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on down on_down(dead: pid, reason: ExitReason) {
                n = match reason {
                    ExitReason::Normal => 0,
                    _ => 1,
                }
            }
            on t {
                let child = spawn P()
                child.monitor(on_down)
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let monitors = positions(function, |op| matches!(op, Operation::Monitor { .. }));
    assert_eq!(monitors.len(), 1);
    let Operation::Monitor {
        handler: monitor_handler,
        ..
    } = op_at(function, monitors[0])
    else {
        unreachable!()
    };
    assert_eq!(*monitor_handler, 0);
}

#[test]
fn gc_builtin_lowers_to_collect_operation() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            on t {
                gc()
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    assert_eq!(count(function, |op| matches!(op, Operation::Collect)), 1);
}

// ---------------------------------------------------------------- functions

#[test]
fn function_calls_lower_to_call_with_function_index() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            fn double(v: int) -> int { v * 2 }
            fn quadruple(v: int) -> int { double(double(v)) }
            on t -> int { quadruple(3) }
        }
        "#,
    );
    let quad = &procedure(&program, "quadruple").function;
    let calls = positions(quad, |op| matches!(op, Operation::Call { .. }));
    assert_eq!(calls.len(), 2);
    for index in calls {
        let Operation::Call {
            function,
            arguments,
        } = op_at(quad, index)
        else {
            unreachable!()
        };
        assert_eq!(*function, 0, "both calls target 'double' at index 0");
        assert_eq!(arguments.len(), 1);
    }
    let handler_function = &handler(&program, "t").function;
    let Operation::Call { function, .. } =
        *positions(handler_function, |op| matches!(op, Operation::Call { .. }))
            .first()
            .map(|index| op_at(handler_function, *index))
            .unwrap()
    else {
        unreachable!()
    };
    assert_eq!(function, 1, "the handler calls 'quadruple' at index 1");
}

#[test]
fn direct_and_mutual_recursion_lower_to_self_referential_calls() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            fn fib(v: int) -> int {
                if v <= 1 { v } else { fib(v - 1) + fib(v - 2) }
            }
            fn is_even(v: int) -> bool {
                if v == 0 { true } else { is_odd(v - 1) }
            }
            fn is_odd(v: int) -> bool {
                if v == 0 { false } else { is_even(v - 1) }
            }
            on t(v: int) -> int { fib(v) }
            on even(value: int) -> bool { is_even(value) }
        }
        "#,
    );
    let fib = &procedure(&program, "fib").function;
    let fib_calls: Vec<usize> = positions(fib, |op| matches!(op, Operation::Call { .. }))
        .iter()
        .filter_map(|index| match op_at(fib, *index) {
            Operation::Call { function: 0, .. } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(
        fib_calls.len(),
        2,
        "fib must contain two recursive calls to itself"
    );

    let even = &procedure(&program, "is_even").function;
    let odd = &procedure(&program, "is_odd").function;
    assert!(
        positions(even, |op| matches!(op, Operation::Call { .. }))
            .iter()
            .any(|index| matches!(op_at(even, *index), Operation::Call { function: 2, .. }))
    );
    assert!(
        positions(odd, |op| matches!(op, Operation::Call { .. }))
            .iter()
            .any(|index| matches!(op_at(odd, *index), Operation::Call { function: 1, .. }))
    );
}

#[test]
fn expression_body_shorthand_for_functions_and_handlers() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 7
            fn answer() -> int => 42
            on get -> int => n
            on calc -> int => answer()
        }
        "#,
    );
    let answer = &procedure(&program, "answer");
    assert_eq!(answer.result, ValueType::Int);
    assert!(
        answer
            .function
            .instructions
            .iter()
            .any(|instruction| matches!(instruction.operation, Operation::Constant(42)))
    );
    let get = handler(&program, "get");
    assert_eq!(get.reply, Some(ValueType::Int));
    let calc = &handler(&program, "calc").function;
    assert_eq!(count(calc, |op| matches!(op, Operation::Call { .. })), 1);
}

#[test]
fn pipe_expression_lowers_to_function_call_with_piped_value_first() {
    let program = lower_ok(
        r#"
        actor P {
            state n = 0
            fn add_scaled(base: int, factor: int) -> int => base + factor * 2
            on t -> int {
                10 |> add_scaled(5)
            }
        }
        "#,
    );
    let function = &handler(&program, "t").function;
    let calls = positions(function, |op| matches!(op, Operation::Call { .. }));
    assert_eq!(calls.len(), 1);
    let Operation::Call { arguments, .. } = op_at(function, calls[0]) else {
        unreachable!()
    };
    assert_eq!(arguments.len(), 2);
    assert!(
        matches!(op_at(function, arguments[0]), Operation::Constant(10)),
        "piped value must become the first argument"
    );
    assert!(
        matches!(op_at(function, arguments[1]), Operation::Constant(5)),
        "explicit argument must follow"
    );
}
