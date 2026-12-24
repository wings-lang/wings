use super::*;

#[test]
fn scheduler_language_request_deadlines_and_cancellation_keep_terminal_outcome() {
    let (runtime, tenant, scheduler) = fixture(2, 4);
    let handle = scheduler.handle();
    let mut module = request_events_fixture();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "Spin".into(),
        kind: wings_abi::HandlerKind::Message,
        parameters: vec![],
        reply: None,
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    });
    let mut entries = data.entries.to_vec();
    entries.push(spin);
    data.entries = entries.into_boxed_slice();
    let owner = handle.spawn(&module, quota()).unwrap();
    let target = handle.spawn(&module, quota()).unwrap();
    let capability = match reply(
        handle
            .request(
                target,
                &module.handler("Fail").unwrap(),
                &[],
                128,
                Duration::from_secs(5),
            )
            .unwrap(),
    ) {
        RequestOutcome::Reply(value) => value,
        outcome => panic!("unexpected capability {outcome:?}"),
    };
    handle
        .send(target, &module.handler("Spin").unwrap(), &[], u64::MAX)
        .unwrap();
    wait_until(|| {
        handle
            .snapshot(target)
            .unwrap()
            .execution
            .is_some_and(|execution| execution.max_steps == u64::MAX)
    });
    for (timeout, mode, expected) in [(0, 0, 100), (60000, 1, 200), (60000, 0, 300)] {
        let begun = handle
            .request(
                owner,
                &module.handler("Ack").unwrap(),
                &[capability, timeout, mode],
                128,
                Duration::from_secs(5),
            )
            .unwrap();
        let outcome = reply(begun);
        assert!(
            matches!(outcome, RequestOutcome::Reply(value) if value > 0 || (mode == 1 && value == 0)),
            "unexpected begin outcome: {outcome:?}"
        );
        if expected == 300 {
            handle.stop(target).unwrap();
        }
        wait_until(|| handle.snapshot(owner).unwrap().committed_state == Some(expected));
    }
    let baseline = handle.snapshot(owner).unwrap().resources;
    assert_eq!(baseline.requests, 0);
    assert_eq!(baseline.messages, 0);
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_exit_diagnostics_keep_old_state_and_survive_cleanup_without_business_leases() {
    let (runtime, tenant, scheduler) = fixture(2, 4);
    let handle = scheduler.handle();
    let module = module();
    assert_eq!(handle.last_exit(), None);
    let first = handle.spawn(&module, quota()).unwrap();
    let result = handle
        .request(
            first,
            &module.handler("Bump").unwrap(),
            &[7],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(result), RequestOutcome::Reply(7));
    let previous_worker = handle.snapshot(first).unwrap().last_worker.unwrap();
    let failed = handle
        .request(
            first,
            &module.handler("FailRequest").unwrap(),
            &[],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(failed), RequestOutcome::Failed);
    let diagnostic = handle.last_exit().unwrap();
    assert_eq!(diagnostic.pid, first);
    assert!(diagnostic.worker < 2);
    let _ = previous_worker;
    assert_eq!(diagnostic.handler(), "FailRequest");
    assert_eq!(
        diagnostic.reason,
        SchedulerExitReason::Managed(ExecutionFault::DivisionByZero)
    );
    assert_eq!(diagnostic.committed_state, Some(7));
    assert!(diagnostic.resources_before_cleanup.bytes > 0);
    assert!(handle.recent_faults().iter().any(|fault| {
        fault.handler.as_deref() == Some("FailRequest")
            && fault.source_line == Some(7)
            && fault.call_stack
                == vec![FaultFrame {
                    function: "FailRequest".into(),
                    source_line: Some(7),
                }]
    }));
    assert_eq!(
        diagnostic.execution.unwrap().fault,
        Some(ExecutionFault::DivisionByZero)
    );
    assert!(handle.snapshot(first).is_err());
    assert_eq!(handle.last_exit(), Some(diagnostic));
    let second = handle.spawn(&module, quota()).unwrap();
    let result = handle
        .request(
            second,
            &module.handler("Bump").unwrap(),
            &[3],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(result), RequestOutcome::Reply(3));
    assert_eq!(handle.last_exit(), Some(diagnostic));
    let budget = handle
        .request(
            second,
            &module.handler("Bump").unwrap(),
            &[9],
            2,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(budget), RequestOutcome::Failed);
    let budget_exit = handle.last_exit().unwrap();
    assert_eq!(budget_exit.pid, second);
    assert_eq!(
        budget_exit.reason,
        SchedulerExitReason::Managed(ExecutionFault::BudgetExhausted)
    );
    assert_eq!(budget_exit.committed_state, Some(3));
    assert_eq!(budget_exit.execution.unwrap().remaining_steps, 0);
    let stopped = handle.spawn(&module, quota()).unwrap();
    handle.stop(stopped).unwrap();
    assert_eq!(handle.last_exit(), Some(budget_exit));
    drop((scheduler, tenant));
    let baseline = runtime.used();
    assert!(baseline.bytes > 0);
    assert_eq!(baseline.processes, 0);
    assert_eq!(baseline.messages, 0);
    assert_eq!(baseline.requests, 0);
    for _ in 0..2 {
        assert_eq!(handle.last_exit(), Some(budget_exit));
        assert_eq!(runtime.used(), baseline);
    }
    drop(handle);
    assert_eq!(runtime.used(), Resources::default());
    assert_eq!(diagnostic.handler(), "FailRequest");
}

#[test]
fn scheduler_reference_exit_does_not_expose_heap_handle_and_active_stop_preserves_failure() {
    let (runtime, tenant, scheduler) = fixture(2, 3);
    let handle = scheduler.handle();
    let mut module = spinning_module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.records = super::super::persistent_state::box_schema();
    data.manifest.state = ValueType::RecordRef(0);
    data.initializer = super::super::persistent_state::record_initializer;
    let pid = handle.spawn_with_heap(&module, quota(), 8).unwrap();
    assert_eq!(handle.byte_state_snapshot(pid).unwrap(), None);
    let failed = handle
        .request(
            pid,
            &module.handler("FailRequest").unwrap(),
            &[],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(failed), RequestOutcome::Failed);
    let diagnostic = handle.last_exit().unwrap();
    assert_eq!(diagnostic.state_type, ValueType::RecordRef(0));
    assert_eq!(diagnostic.committed_state, None);
    assert_eq!(diagnostic.byte_state, None);
    assert!(diagnostic.execution.unwrap().heap.is_some());
    let busy = handle.spawn_with_heap(&module, quota(), 8).unwrap();
    handle
        .send(busy, &module.handler("Spin").unwrap(), &[], u64::MAX)
        .unwrap();
    wait_until(|| handle.snapshot(busy).unwrap().execution.is_some());
    handle.stop(busy).unwrap();
    wait_until(|| handle.snapshot(busy).is_err());
    assert_eq!(handle.last_exit(), Some(diagnostic));
    let busy = handle.spawn_with_heap(&module, quota(), 8).unwrap();
    handle
        .send(busy, &module.handler("Spin").unwrap(), &[], u64::MAX)
        .unwrap();
    wait_until(|| handle.snapshot(busy).unwrap().execution.is_some());
    drop((scheduler, tenant));
    assert_eq!(handle.last_exit(), Some(diagnostic));
    drop(handle);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_shared_reply_capacity_spans_actors_and_preserves_mixed_types_after_close() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 3,
            requests: 3,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let integers = module();
    let mut booleans = module();
    Arc::get_mut(&mut booleans.inner).unwrap().manifest.handlers[1].reply = Some(ValueType::Bool);
    let first = handle.spawn(&integers, quota()).unwrap();
    let second = handle.spawn(&booleans, quota()).unwrap();
    let unused = handle.spawn(&integers, quota()).unwrap();
    let mut int_result = handle
        .request(
            first,
            &integers.handler("Bump").unwrap(),
            &[7],
            32,
            Duration::from_secs(60),
        )
        .unwrap();
    let mut bool_result = handle
        .request(
            second,
            &booleans.handler("Bump").unwrap(),
            &[1],
            32,
            Duration::from_secs(60),
        )
        .unwrap();
    let mut unit_result = handle
        .request(
            second,
            &booleans.handler("Ack").unwrap(),
            &[],
            32,
            Duration::from_secs(60),
        )
        .unwrap();
    wait_until(|| {
        handle.snapshot(first).unwrap().committed_state == Some(7)
            && handle.snapshot(second).unwrap().committed_state == Some(1)
            && handle.snapshot(second).unwrap().owner.is_none()
            && handle.snapshot(second).unwrap().queued == 0
    });
    assert_eq!(int_result.reply_type(), ValueType::Int);
    assert_eq!(bool_result.reply_type(), ValueType::Bool);
    assert_eq!(unit_result.reply_type(), ValueType::Unit);
    assert_eq!(handle.snapshot(first).unwrap().resources.requests, 1);
    assert_eq!(handle.snapshot(second).unwrap().resources.requests, 2);
    assert_eq!(handle.snapshot(unused).unwrap().resources.requests, 0);
    let baseline = runtime.used();
    assert_eq!(
        handle
            .request(
                unused,
                &integers.handler("Get").unwrap(),
                &[],
                32,
                Duration::from_secs(60)
            )
            .err()
            .unwrap(),
        crate::RuntimeError::RequestTableFull.as_str()
    );
    assert_eq!(runtime.used(), baseline);
    assert_eq!(
        int_result.try_take().unwrap(),
        Some(RequestOutcome::Reply(7))
    );
    let replacement = handle
        .request(
            unused,
            &integers.handler("Bump").unwrap(),
            &[9],
            32,
            Duration::from_secs(60),
        )
        .unwrap();
    assert_eq!(reply(replacement), RequestOutcome::Reply(9));
    drop((scheduler, handle, integers, booleans, tenant));
    assert_eq!(runtime.used().requests, 2);
    assert_eq!(runtime.used().processes, 0);
    assert_eq!(
        bool_result.try_take().unwrap(),
        Some(RequestOutcome::Reply(1))
    );
    assert_eq!(
        unit_result.try_take().unwrap(),
        Some(RequestOutcome::Reply(0))
    );
    assert_eq!(runtime.used().requests, 0);
    assert!(runtime.used().bytes > 0);
    drop((int_result, bool_result, unit_result));
    assert_eq!(runtime.used(), Resources::default());
}
