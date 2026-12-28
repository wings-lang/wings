use super::*;

#[test]
fn scheduler_hostcall_metrics_and_graceful_drain_end_to_end() {
    unsafe extern "C" fn hostcall_entry(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        let Some(effect_call) = (unsafe { (*context).effect_call }) else {
            return wings_abi::STATUS_INVALID_CONTROL;
        };
        // SAFETY: `Call` handler declares 2 parameters, so runtime supplies 2 readable `i64` args.
        let args = unsafe { std::slice::from_raw_parts(arguments, 2) };
        let roots = [args[0] as u64, args[1] as u64];
        let frame = wings_abi::ShadowFrame {
            previous: std::ptr::null(),
            slots: roots.as_ptr(),
            count: roots.len(),
        };
        // SAFETY: `frame` and `roots` stay live on this stack frame until cleared below.
        unsafe {
            (*context).roots = &frame;
        }
        let request = wings_abi::EffectRequest {
            operation: wings_abi::EFFECT_HOSTCALL,
            handler: 0,
            target: 0,
            arguments,
            count: 2,
            context_count: 0,
            callback: 0,
            timeout_ms: 1000,
            list_mask: 0,
            bytes_mask: 0b10,
            string_mask: 0b01,
        };
        let mut reply_ref = 0i64;
        // SAFETY: `effect_call` came from `context`; `request` (2 valid args) and `reply_ref` are valid.
        let status = unsafe { effect_call(context, &request, &mut reply_ref) };
        // SAFETY: `context` is valid; unlinking `frame` before return prevents dangling `roots`.
        unsafe {
            (*context).roots = std::ptr::null();
            if status == wings_abi::STATUS_OK {
                ((*context).output).state = state;
                ((*context).output).reply = reply_ref;
            }
        }
        status
    }

    let manifest = Manifest {
        records: Vec::new(),
        list_schemas: Vec::new(),
        map_schemas: Vec::new(),
        init_parameters: Vec::new(),
        init_source_parameters: None,
        format: wings_artifact::FORMAT_VERSION,
        abi: wings_abi::SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "HostcallActor".into(),
        state: ValueType::Int,
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Call".into(),
            kind: wings_abi::HandlerKind::Request,
            parameters: vec![
                ("cap".into(), ValueType::StringRef),
                ("payload".into(), ValueType::BytesRef),
            ],
            reply: Some(ValueType::BytesRef),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        }],
        uses_heap: true,
        capabilities: vec![("clock.now_ms".into(), false)],
        supervisor: None,
        functions: Vec::new(),
    };
    let module = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: entry,
            entries: vec![hostcall_entry as wings_abi::ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };
    let call_handler = module.handler("Call").unwrap();
    let limit = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 256,
        requests: 64,
    };
    let root = ResourceAccount::runtime(limit);
    let tenant = root.tenant(limit).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let actor_limit = Resources {
        bytes: 8 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };

    assert!(handle.spawn_with_heap(&module, actor_limit, 64).is_err());
    handle.grant_default_capability("clock.now_ms");
    let denied_pid = handle.spawn_with_heap(&module, actor_limit, 64).unwrap();
    let mut denied_req = handle
        .request_values(
            denied_pid,
            &call_handler,
            &[
                crate::MessageValue::String("denied"),
                crate::MessageValue::Bytes(&[]),
            ],
            10_000,
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(
        denied_req.wait(Duration::from_secs(2)).unwrap(),
        Some(crate::RequestOutcome::Failed)
    );
    let faults = handle.recent_faults();
    assert!(!faults.is_empty());
    assert_eq!(faults[0].actor, "HostcallActor");
    assert_eq!(faults[0].handler.as_deref(), Some("Call"));
    assert_eq!(faults[0].fault.as_deref(), Some("HostcallRejected"));

    // 2. Authorized actor calls built-in `clock.now_ms` and receives 8-byte epoch ms.
    let ok_pid = handle.spawn_with_heap(&module, actor_limit, 64).unwrap();
    let mut ok_req = handle
        .request_values(
            ok_pid,
            &call_handler,
            &[
                crate::MessageValue::String("clock.now_ms"),
                crate::MessageValue::Bytes(&[]),
            ],
            10_000,
            Duration::from_secs(2),
        )
        .unwrap();
    match ok_req.wait(Duration::from_secs(2)).unwrap() {
        Some(crate::RequestOutcome::ReplyBytes(bytes)) => {
            assert_eq!(bytes.as_slice().len(), 8);
            let now_ms = u64::from_be_bytes(bytes.as_slice().try_into().unwrap());
            assert!(now_ms > 0);
        }
        other => panic!("expected 8-byte clock reply, got {other:?}"),
    }
    let metrics = handle.metrics();
    assert!(metrics.completed_messages >= 1);
    assert!(metrics.failed_messages >= 1);

    // 3. Graceful drain completes cleanly and rejects subsequent ingress.
    let report = handle.drain(Duration::from_secs(2));
    assert!(report.drained);
    assert!(handle.is_draining());
    assert!(
        handle
            .send_values(
                ok_pid,
                &call_handler,
                &[
                    crate::MessageValue::String("clock.now_ms"),
                    crate::MessageValue::Bytes(&[]),
                ],
                10_000,
            )
            .is_err()
    );
    let metrics = handle.metrics();
    assert!(metrics.rejected_messages >= 1);
    assert!(metrics.rejections.draining >= 1);

    drop((denied_req, ok_req, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn send_values_and_request_values_bypass_global_scheduler_lock() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[1].parameters =
        vec![("value".into(), ValueType::BytesRef)];
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[3].parameters =
        vec![("value".into(), ValueType::BytesRef)];
    let store = module.handler("Store").unwrap();
    let read = module.handler("Read").unwrap();
    let pid = handle.spawn_with_heap(&module, limits, 8).unwrap();

    // Hold the global scheduler Mutex<State> while issuing both send_values and
    // request_values. If either touched the global lock, this would deadlock.
    let state_guard = handle.shared.lock();
    handle
        .send_values(pid, &store, &[MessageValue::Bytes(b"hello")], 64)
        .unwrap();
    let mut req = handle
        .request_values(
            pid,
            &read,
            &[MessageValue::Bytes(b"world")],
            64,
            Duration::from_secs(5),
        )
        .unwrap();
    drop(state_guard);

    let outcome = req.wait(Duration::from_secs(5)).unwrap();
    assert!(matches!(outcome, Some(RequestOutcome::Reply(_))));
    drop((outcome, req, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn scheduler_supports_more_than_256_concurrent_requests() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 512,
        requests: 512,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 512,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let read = module.handler("Read").unwrap();
    let pid_a = handle.spawn(&module, limits).unwrap();
    let pid_b = handle.spawn(&module, limits).unwrap();

    let mut pending = Vec::with_capacity(320);
    for i in 0..320 {
        let target = if i % 2 == 0 { pid_a } else { pid_b };
        pending.push(
            handle
                .request(target, &read, &[], 64, Duration::from_secs(5))
                .unwrap(),
        );
    }
    for mut req in pending {
        let outcome = req.wait(Duration::from_secs(5)).unwrap();
        assert!(matches!(outcome, Some(RequestOutcome::Reply(0))));
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[cfg(unix)]
#[test]
fn reply_wake_fd_notifies_immediately_on_request_completion() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let get = module.handler("Get").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();

    let mut fds = [-1; 2];
    // SAFETY: `fds` is a writable 2-element `c_int` array for `pipe(2)`.
    let pipe_rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    assert_eq!(pipe_rc, 0);
    handle.set_reply_wake_fd_shard(0, fds[1]);
    let mut req = handle
        .request(pid, &get, &[], 64, Duration::from_secs(5))
        .unwrap();
    let mut pfd = libc::pollfd {
        fd: fds[0],
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` points to 1 valid `pollfd` referencing the open read end `fds[0]`.
    let ready = unsafe { libc::poll(&mut pfd, 1, 2000) };
    assert!(ready > 0 && (pfd.revents & libc::POLLIN) != 0);
    let mut byte = 0u8;
    // SAFETY: `fds[0]` is an open pipe read end and `byte` is a valid 1-byte output buffer.
    let nread = unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) };
    assert_eq!(nread, 1);
    handle.ack_reply_wake_shard(0);
    assert_eq!(
        req.wait(Duration::ZERO).unwrap(),
        Some(RequestOutcome::Reply(0))
    );
    handle.set_reply_wake_fd_shard(0, -1);
    // SAFETY: Both pipe fds were created by `pipe(2)` above and `fds[1]` has been detached.
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    drop((req, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

// Stresses multi-producer fast-send concurrency against continuous worker
// drains: bursts refill the mailbox while the worker empties it, so segment
// allocation, reservation scans, and lazy growth charging interleave across
// threads. Any lost or duplicated envelope corrupts the exact final state
// total.
#[test]
fn concurrent_fast_producers_preserve_exact_state_total() {
    const THREADS: usize = 4;
    const ROUNDS: usize = 24;
    const BURST: usize = 64;
    for iteration in 0..4 {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 4,
            messages: 1024,
            requests: 16,
        };
        let root = ResourceAccount::runtime(limits);
        let tenant = root.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 2,
                requests: 4,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = crate::tests::module();
        let add = module.handler("Add").unwrap();
        let get = module.handler("Get").unwrap();
        let pid = handle.spawn(&module, limits).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..THREADS {
                let handle = handle.clone();
                let add = add.clone();
                scope.spawn(move || {
                    for round in 0..ROUNDS {
                        for index in 0..BURST {
                            let value = (round * BURST + index) as i64;
                            let deadline = Instant::now() + Duration::from_secs(10);
                            while handle.send(pid, &add, &[value], 4096).is_err() {
                                assert!(Instant::now() < deadline, "send never drained");
                                std::thread::yield_now();
                            }
                        }
                        // Idle gaps let the worker drain the mailbox to
                        // empty before the next burst refills it.
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
            }
        });
        // Every thread replays values `0..ROUNDS*BURST`, so the final state is
        // the per-thread triangular sum times the thread count — an exact
        // total any lost or duplicated envelope would corrupt.
        let n = (ROUNDS * BURST) as i64;
        let total = THREADS as i64 * n * (n - 1) / 2;
        let mut request = {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match handle.request(pid, &get, &[], 32, Duration::from_secs(5)) {
                    Ok(request) => break request,
                    Err(_) => {
                        assert!(Instant::now() < deadline, "request never admitted");
                        std::thread::yield_now();
                    }
                }
            }
        };
        assert_eq!(
            request.wait(Duration::from_secs(10)).unwrap(),
            Some(RequestOutcome::Reply(total)),
            "iteration {iteration}"
        );
        drop(request);
        drop((handle, scheduler, module, tenant));
        assert_eq!(root.used(), Resources::default(), "iteration {iteration}");
    }
}

#[test]
fn concurrent_fast_producers_racing_stop_leave_zero_leaks() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 32,
        messages: 1024,
        requests: 32,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();

    for _ in 0..16 {
        let pid = handle.spawn(&module, limits).unwrap();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let handle = handle.clone();
                let add = add.clone();
                scope.spawn(move || {
                    for i in 0..64i64 {
                        let _ = handle.send(pid, &add, &[i], 4096);
                    }
                });
            }
            std::thread::yield_now();
            let _ = handle.stop(pid);
        });
    }

    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn sampled_latency_histograms_fill_while_actors_run_and_wake() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 1 << 16,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let pid = handle.spawn(&module, limits).unwrap();
    let add = module.handler("Add").unwrap();
    let idle = |handle: &SchedulerHandle| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = handle.snapshot(pid).unwrap();
            if snapshot.queued == 0 && snapshot.owner.is_none() {
                return;
            }
            assert!(Instant::now() < deadline, "actor never went idle");
            std::thread::yield_now();
        }
    };
    // One message at a time to an idle actor: each is an idle-to-runnable
    // transition, of which one in 16 is timed.
    for _ in 0..400 {
        handle.send(pid, &add, &[1], 64).unwrap();
        idle(&handle);
    }
    // A burst: workers run it in batches, of which one in 64 is timed.
    for _ in 0..4000 {
        handle.send(pid, &add, &[1], 64).unwrap();
    }
    idle(&handle);
    let latencies = handle.metrics().latencies;
    assert!(
        latencies.schedule_delay.count > 0,
        "no schedule delay was sampled"
    );
    assert!(
        latencies.execution_slice.count > 0,
        "no execution slice was sampled"
    );
    // Sampling keeps the counts well below the number of messages.
    assert!(latencies.execution_slice.count < 4400);
    // Nothing asked or timed out, so those stay empty.
    assert_eq!(latencies.ask_lifecycle.count, 0);
    assert_eq!(latencies.ask_timeout_lag.count, 0);
    // The per-handler table saw the same sampled slices, under the handler's
    // name.
    let handlers = handle.metrics().handlers;
    let add_row = handlers
        .iter()
        .find(|row| row.handler == "Add")
        .expect("a sampled Add slice");
    assert!(add_row.samples > 0 && add_row.sum_ns > 0 && add_row.max_ns > 0);
    assert!(add_row.samples <= latencies.execution_slice.count);
    assert!(add_row.sum_ns <= latencies.execution_slice.sum_ns);
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}
