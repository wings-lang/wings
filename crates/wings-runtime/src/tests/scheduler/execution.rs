use super::*;

#[test]
fn scheduler_runs_more_actors_than_workers_and_migrates_without_reinitializing() {
    fn assert_send_sync<Value: Send + Sync>() {}
    assert_send_sync::<Scheduler>();
    assert_send_sync::<SchedulerHandle>();
    let (runtime, tenant, scheduler) = fixture(2, 8);
    let handle = scheduler.handle();
    let module = module();
    let actors: Vec<_> = (0..8)
        .map(|_| handle.spawn(&module, quota()).unwrap())
        .collect();
    assert!(handle.spawn(&module, quota()).is_err());
    for round in 1..=8 {
        for (index, pid) in actors.iter().copied().enumerate() {
            let request = handle
                .request(
                    pid,
                    &module.handler("Bump").unwrap(),
                    &[(index + 1) as i64],
                    32,
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(
                reply(request),
                RequestOutcome::Reply((round * (index + 1)) as i64)
            );
            let snapshot = handle.snapshot(pid).unwrap();
            assert_eq!(snapshot.owner, None);
        }
    }
    drop((scheduler, handle, tenant, module));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_concurrent_producers_preserve_single_actor_fifo_and_state() {
    let (runtime, tenant, scheduler) = fixture(3, 4);
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, quota()).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let handle = handle.clone();
            let handler = module.handler("Bump").unwrap();
            scope.spawn(move || {
                let mut previous = 0;
                for _ in 0..32 {
                    let request = handle
                        .request(pid, &handler, &[1], 32, Duration::from_secs(5))
                        .unwrap();
                    let RequestOutcome::Reply(value) = reply(request) else {
                        panic!("unexpected request outcome")
                    };
                    assert!(value > previous);
                    previous = value;
                }
            });
        }
    });
    let value = handle
        .request(
            pid,
            &module.handler("Get").unwrap(),
            &[],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(value), RequestOutcome::Reply(128));
    assert!(handle.snapshot(pid).unwrap().last_worker.is_some());
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_rejects_foreign_schema_and_rolls_back_failed_spawn() {
    let (runtime, tenant, scheduler) = fixture(2, 2);
    let handle = scheduler.handle();
    let module = module();
    let baseline = runtime.used();
    assert!(handle.spawn(&module, limits(0)).is_err());
    assert_eq!(runtime.used(), baseline);
    let pid = handle.spawn(&module, quota()).unwrap();
    let baseline = runtime.used();
    for handler in [
        module.handler("Bump").unwrap(),
        super::super::module().handler("Add").unwrap(),
    ] {
        assert!(handle.send(pid, &handler, &[1], 32).is_err());
    }
    assert!(
        handle
            .send(pid, &module.handler("Bool").unwrap(), &[2], 32)
            .is_err()
    );
    assert!(
        handle
            .send(pid, &module.handler("Unit").unwrap(), &[1], 32)
            .is_err()
    );
    assert!(
        handle
            .request(
                pid,
                &module.handler("Add").unwrap(),
                &[1],
                32,
                Duration::from_secs(1)
            )
            .is_err()
    );
    assert_eq!(runtime.used(), baseline);
    let foreign = fixture(1, 1);
    assert!(foreign.2.handle().snapshot(pid).is_err());
    handle.stop(pid).unwrap();
    assert!(handle.snapshot(pid).is_err());
    let replacement = handle.spawn(&module, quota()).unwrap();
    assert_ne!(pid, replacement);
    assert!(
        handle
            .send(pid, &module.handler("Add").unwrap(), &[1], 32)
            .is_err()
    );
    drop((foreign, scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_deadline_and_cancel_do_not_retract_messages_and_failure_retires_pid() {
    let (runtime, tenant, scheduler) = fixture(2, 2);
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, quota()).unwrap();
    let expired = handle
        .request(
            pid,
            &module.handler("Bump").unwrap(),
            &[1],
            32,
            Duration::ZERO,
        )
        .unwrap();
    assert_eq!(reply(expired), RequestOutcome::TimedOut);
    let cancelled = handle
        .request(
            pid,
            &module.handler("Bump").unwrap(),
            &[1],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    cancelled.cancel().unwrap();
    assert!(matches!(
        reply(cancelled),
        RequestOutcome::Cancelled | RequestOutcome::Reply(2)
    ));
    let read = handle
        .request(
            pid,
            &module.handler("Get").unwrap(),
            &[],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(read), RequestOutcome::Reply(2));
    let unit = handle
        .request(
            pid,
            &module.handler("Ack").unwrap(),
            &[],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(unit), RequestOutcome::Reply(0));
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
    wait_until(|| handle.snapshot(pid).is_err());
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn failed_slow_completion_traces_reply_publication_before_observation() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let trace = crate::RequestTraceConfig::default()
        .with_targets(&[7])
        .unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 4,
            request_trace: Some(trace),
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    handle.enable_request_trace();
    let module = module();
    let pid = handle.spawn(&module, quota()).unwrap();
    let request = handle
        .request(
            pid,
            &module.handler("Bump").unwrap(),
            &[7],
            2,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(reply(request), RequestOutcome::Failed);

    let snapshot = handle.request_trace_snapshot().unwrap();
    assert_eq!(snapshot.requests.len(), 1);
    let events = &snapshot.requests[0].events;
    let phases = events.iter().map(|event| event.phase).collect::<Vec<_>>();
    let published = phases
        .iter()
        .position(|phase| *phase == "reply_publish")
        .unwrap_or_else(|| panic!("missing reply publication: {phases:?}"));
    let observed = phases
        .iter()
        .position(|phase| *phase == "observed")
        .unwrap_or_else(|| panic!("missing observation: {phases:?}"));
    assert!(published < observed, "{phases:?}");
    assert_eq!(events[published].worker, Some(0));
    assert_eq!(events[observed].phase, "observed");

    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_result_leases_outlive_shutdown_but_handle_cannot_execute() {
    let (runtime, tenant, scheduler) = fixture(2, 2);
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, quota()).unwrap();
    let result = handle
        .request(
            pid,
            &module.handler("Get").unwrap(),
            &[],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    drop((scheduler, tenant));
    assert!(handle.snapshot(pid).is_err());
    assert!(handle.spawn(&module, quota()).is_err());
    assert!(matches!(
        reply(result),
        RequestOutcome::Failed | RequestOutcome::Reply(0)
    ));
    assert!(runtime.used().bytes > 0);
    drop(handle);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_pins_live_stack_bounds_mailbox_and_stops_without_starving_other_actors() {
    let (runtime, tenant, scheduler) = fixture(2, 4);
    let handle = scheduler.handle();
    let module = spinning_module();
    // One message executing (`Spin`) plus one queued: the process message quota
    // is the mailbox bound.
    let busy = handle
        .spawn(
            &module,
            Resources {
                messages: 2,
                ..quota()
            },
        )
        .unwrap();
    let healthy = handle.spawn(&module, quota()).unwrap();
    assert_eq!(handle.byte_state_snapshot(healthy).unwrap(), None);
    handle
        .send(busy, &module.handler("Spin").unwrap(), &[], u64::MAX)
        .unwrap();
    wait_until(|| handle.snapshot(busy).unwrap().execution.is_some());
    assert!(handle.snapshot(busy).unwrap().owner.is_some());
    assert!(handle.byte_state_snapshot(busy).is_err());
    let queued = handle
        .request(
            busy,
            &module.handler("Get").unwrap(),
            &[],
            32,
            Duration::from_secs(5),
        )
        .unwrap();
    let baseline = handle.snapshot(busy).unwrap().resources;
    assert!(
        handle
            .send(busy, &module.handler("Add").unwrap(), &[1], 32)
            .is_err()
    );
    assert_eq!(handle.snapshot(busy).unwrap().resources, baseline);
    for expected in 1..=8 {
        let request = handle
            .request(
                healthy,
                &module.handler("Bump").unwrap(),
                &[1],
                32,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(reply(request), RequestOutcome::Reply(expected));
        // Worker affinity is sticky but not a hard guarantee: suspended actors
        // are stealable and BEAM-style compaction may route a re-enqueued actor
        // to a different worker, so hypervisor jitter on shared CI runners can
        // legitimately migrate `busy`. Assert only that the actor stays owned
        // and live-scheduled throughout the starvation check.
        let snapshot = handle.snapshot(busy).unwrap();
        assert!(snapshot.owner.is_some());
        assert!(snapshot.execution.is_some());
    }
    handle.stop(busy).unwrap();
    assert_eq!(reply(queued), RequestOutcome::Failed);
    wait_until(|| handle.snapshot(busy).is_err());
    handle
        .send(healthy, &module.handler("Spin").unwrap(), &[], u64::MAX)
        .unwrap();
    wait_until(|| handle.snapshot(healthy).unwrap().owner.is_some());
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scheduler_large_mailboxes_bound_queued_messages_and_release_full_queues_on_stop() {
    for capacity in [64, 100, 256] {
        let limits = Resources {
            messages: 512,
            requests: 512,
            ..quota()
        };
        let runtime = ResourceAccount::runtime(Resources {
            bytes: limits.bytes * 2,
            ..limits
        });
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                capacity: 2,
                requests: 256,
                slice_steps: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = spinning_module();
        let baseline = runtime.used();
        // An actor that may never hold a message cannot be spawned.
        assert!(
            handle
                .spawn(
                    &module,
                    Resources {
                        messages: 0,
                        ..limits
                    }
                )
                .is_err()
        );
        assert_eq!(runtime.used(), baseline);
        assert!(
            handle
                .spawn(&module, Resources { bytes: 1, ..limits })
                .is_err()
        );
        assert_eq!(runtime.used(), baseline);
        for ancestor in [&runtime, &tenant] {
            let blocked = ancestor
                .reserve(Resources {
                    bytes: ancestor.limit().bytes - ancestor.used().bytes,
                    ..Resources::default()
                })
                .unwrap();
            let baseline = runtime.used();
            assert!(handle.spawn(&module, limits).is_err());
            assert_eq!(runtime.used(), baseline);
            drop(blocked);
        }
        // `capacity` queued messages plus the one `Spin` executes.
        let busy = handle
            .spawn(
                &module,
                Resources {
                    messages: capacity as u64 + 1,
                    ..limits
                },
            )
            .unwrap();
        let healthy = handle.spawn(&module, limits).unwrap();
        handle
            .send(busy, &module.handler("Spin").unwrap(), &[], u64::MAX)
            .unwrap();
        wait_until(|| handle.snapshot(busy).unwrap().execution.is_some());
        let mut pending = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            pending.push(
                handle
                    .request(
                        busy,
                        &module.handler("Get").unwrap(),
                        &[],
                        32,
                        Duration::from_secs(5),
                    )
                    .unwrap(),
            );
        }
        let snapshot = handle.snapshot(busy).unwrap();
        assert_eq!(snapshot.queued, capacity);
        assert_eq!(snapshot.resources.messages, capacity as u64 + 1);
        assert_eq!(snapshot.resources.requests, capacity as u64);
        let baseline = runtime.used();
        assert!(crate::RuntimeError::is_resource_exhausted_at(
            &handle
                .send(busy, &module.handler("Add").unwrap(), &[1], 32)
                .unwrap_err(),
            crate::ResourceLevel::Process
        ));
        assert!(crate::RuntimeError::is_resource_exhausted_at(
            &handle
                .request(
                    busy,
                    &module.handler("Get").unwrap(),
                    &[],
                    32,
                    Duration::from_secs(5)
                )
                .err()
                .unwrap(),
            crate::ResourceLevel::Process
        ));
        let m = handle.metrics();
        assert!(m.rejected_messages >= 2);
        assert!(m.rejections.process_quota >= 2);
        assert!(m.rejections.quota_messages >= 2);
        assert_eq!(runtime.used(), baseline);
        if capacity == 256 {
            assert_eq!(
                handle
                    .request(
                        healthy,
                        &module.handler("Get").unwrap(),
                        &[],
                        32,
                        Duration::from_secs(5)
                    )
                    .err()
                    .unwrap(),
                crate::RuntimeError::RequestTableFull.as_str()
            );
            assert_eq!(runtime.used(), baseline);
        }
        handle
            .send(healthy, &module.handler("Add").unwrap(), &[7], 32)
            .unwrap();
        wait_until(|| handle.snapshot(healthy).unwrap().committed_state == Some(7));
        handle.stop(busy).unwrap();
        for mut request in pending {
            assert_eq!(
                request.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Failed)
            );
            assert!(request.try_take().is_err());
        }
        wait_until(|| handle.snapshot(busy).is_err());
        assert_eq!(runtime.used().requests, 0);
        assert!(
            handle
                .send(busy, &module.handler("Add").unwrap(), &[1], 32)
                .is_err()
        );
        drop((scheduler, handle, module, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
