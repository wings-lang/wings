use super::*;

#[test]
fn all_admitted_requests_fail_with_terminating_actor() {
    static ENTERED: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);

    struct ReleaseOnDrop;
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            RELEASE.store(true, Ordering::Release);
        }
    }

    unsafe extern "C" fn gated_failure(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        ENTERED.store(true, Ordering::Release);
        while !RELEASE.load(Ordering::Acquire) {
            std::thread::yield_now();
        }
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe {
            (*context).output = ScalarOutput {
                state: 99,
                reply: 99,
            };
        }
        wings_abi::STATUS_DIVISION_BY_ZERO
    }

    const COUNT: usize = 8;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: COUNT as u64,
        requests: COUNT as u64,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: COUNT,
            requests: COUNT,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = crate::tests::module();
    let failure_index = module
        .manifest()
        .handlers
        .iter()
        .position(|handler| handler.name == "FailRequest")
        .unwrap();
    Arc::get_mut(&mut module.inner).unwrap().entries[failure_index] = gated_failure;
    let pid = handle.spawn(&module, limits).unwrap();
    let failure = module.handler("FailRequest").unwrap();
    let get = module.handler("Get").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = handle.snapshot(pid).unwrap();
        if snapshot.owner.is_none() && snapshot.queued == 0 {
            break;
        }
        assert!(Instant::now() < deadline, "actor did not become idle");
        std::thread::yield_now();
    }

    ENTERED.store(false, Ordering::Release);
    RELEASE.store(false, Ordering::Release);
    // If an admission assertion unwinds, release the native worker before
    // scheduler shutdown joins its thread.
    let release_on_drop = ReleaseOnDrop;
    let mut tickets = Vec::with_capacity(COUNT);
    tickets.push(
        handle
            .request(pid, &failure, &[], 32, Duration::from_secs(5))
            .unwrap(),
    );
    let entered_deadline = Instant::now() + Duration::from_secs(5);
    while !ENTERED.load(Ordering::Acquire) {
        assert!(Instant::now() < entered_deadline, "failure did not start");
        std::thread::yield_now();
    }

    // The sole worker is stopped inside the first handler. Admit seven more
    // requests while that FIFO head is in flight, then release the failure.
    for _ in 1..COUNT {
        tickets.push(
            handle
                .request(pid, &get, &[], 32, Duration::from_secs(5))
                .unwrap(),
        );
    }
    let state = handle.shared.lock();
    assert_eq!(
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .queued(),
        COUNT - 1
    );
    drop(state);
    RELEASE.store(true, Ordering::Release);

    for (index, mut ticket) in tickets.into_iter().enumerate() {
        assert_eq!(
            ticket.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Failed),
            "admitted request {index}"
        );
    }
    wait_for_actor_retirement(&handle, pid);
    let exit = handle.last_exit().expect("failure exit snapshot");
    assert_eq!(exit.pid, pid);
    assert_eq!(exit.handler(), "FailRequest");
    drop((
        release_on_drop,
        failure,
        get,
        handle,
        scheduler,
        tenant,
        module,
    ));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn rejected_native_worker_stacks_join_and_restore_all_startup_reservations() {
    fn reject(maximum: usize) -> Result<(), &'static str> {
        assert_eq!(maximum, THREAD_STACK + 65536);
        assert!(
            std::thread::current()
                .name()
                .unwrap()
                .starts_with("wings-worker-")
        );
        Err("injected native worker stack rejection")
    }
    for workers in [1, 2] {
        let limits = Resources {
            bytes: 32 << 20,
            ..Resources::default()
        };
        let root = ResourceAccount::runtime_accounted(limits).unwrap();
        let bootstrap = root.used();
        let tenant = root.tenant_accounted(limits).unwrap();
        let baseline = root.used();
        let config = SchedulerConfig {
            workers,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        };
        assert_eq!(
            Scheduler::new_with_stack_check(&tenant, config, reject)
                .err()
                .as_deref(),
            Some("injected native worker stack rejection")
        );
        assert_eq!(root.used(), baseline);
        let scheduler = Scheduler::new(&tenant, config).unwrap();
        drop(scheduler);
        assert_eq!(root.used(), baseline);
        drop(tenant);
        assert_eq!(root.used(), bootstrap);
    }
}

#[test]
fn one_rejected_native_worker_joins_siblings_and_releases_timer_and_pool_startup() {
    fn reject_second(maximum: usize) -> Result<(), &'static str> {
        if std::thread::current().name() == Some("wings-worker-1") {
            Err("injected second worker stack rejection")
        } else {
            crate::native::stack::check_current(maximum)
        }
    }
    let limits = Resources {
        bytes: 32 << 20,
        ..Resources::default()
    };
    let root = ResourceAccount::runtime_accounted(limits).unwrap();
    let bootstrap = root.used();
    let tenant = root.tenant_accounted(limits).unwrap();
    let baseline = root.used();
    let config = SchedulerConfig {
        workers: 2,
        capacity: 1,
        requests: 1,
        ..SchedulerConfig::default()
    };
    assert_eq!(
        Scheduler::new_with_stack_check(&tenant, config, reject_second)
            .err()
            .as_deref(),
        Some("injected second worker stack rejection")
    );
    assert_eq!(root.used(), baseline);
    drop(tenant);
    assert_eq!(root.used(), bootstrap);
}

#[test]
fn actor_resources_drain_before_the_last_cancellation_token_drops() {
    for workers in [1, 2] {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 2,
            messages: 2,
            requests: 2,
        };
        let root = ResourceAccount::runtime(limits);
        let tenant = root.tenant(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers,
                capacity: 1,
                requests: 1,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = module();
        let pid = handle.spawn(&module, limits).unwrap();
        let mut request = handle
            .request(
                pid,
                &module.handler("Read").unwrap(),
                &[],
                64,
                Duration::from_secs(5),
            )
            .unwrap();
        let outcome = request.wait(Duration::from_secs(5)).unwrap();
        assert!(matches!(outcome, Some(RequestOutcome::Reply(0))));
        drop(request);
        let (account, token) = {
            let state = handle.shared.lock();
            let actor = state.actor(handle.shared.identity, pid).unwrap();
            (
                actor.account().clone(),
                actor.mailbox.inner.cancellation_token(),
            )
        };
        handle.stop(pid).unwrap();
        assert_eq!(account.used().processes, 0);
        token.cancel();
        drop(token);
        let deadline = Instant::now() + Duration::from_secs(5);
        while account.used() != Resources::default() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(account.used(), Resources::default());
        drop((account, handle, scheduler, tenant, module));
        assert_eq!(root.used(), Resources::default());
    }
}

#[test]
fn monitor_arena_retires_watchers_and_owned_monitors_without_leaking_pending_or_self_links() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 16,
        messages: 64,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let a = handle.spawn(&module, limits).unwrap();
    let b = handle.spawn(&module, limits).unwrap();
    let c = handle.spawn(&module, limits).unwrap();

    {
        let mut state = handle.shared.lock();
        let make_mon = |st: &State, owner: SchedulerPid, cap: i64, reason: Option<i64>| {
            let acc = st.actor(handle.shared.identity, owner).unwrap().account();
            let env_charge = acc
                .reserve_envelope(std::mem::size_of::<Envelope>() as u64)
                .unwrap();
            let node_charge = acc
                .reserve(Resources {
                    bytes: std::mem::size_of::<MonitorEntry>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            Box::new(MonitorEntry {
                id: 0,
                owner,
                target_capability: cap,
                handler_index: 0,
                fast_eligible: false,
                max_steps: 32,
                reason,
                envelope_charge: env_charge,
                _node_charge: node_charge,
                next: None,
            })
        };
        let cap_a = state.actor(handle.shared.identity, a).unwrap().capability();
        let cap_b = state.actor(handle.shared.identity, b).unwrap().capability();
        let cap_c = state.actor(handle.shared.identity, c).unwrap().capability();
        let m_self = make_mon(&state, b, cap_b, None);
        let m_b_watches_c = make_mon(&state, b, cap_c, None);
        let m_b_pending = make_mon(&state, b, 9999, Some(-1));
        let m_a_watches_b = make_mon(&state, a, cap_b, None);
        let m_c_watches_a = make_mon(&state, c, cap_a, None);
        {
            let st = &mut *state;
            st.monitors.insert(&mut st.slots, m_self, Some(b));
            st.monitors.insert(&mut st.slots, m_b_watches_c, Some(c));
            st.monitors.insert(&mut st.slots, m_b_pending, None);
            st.monitors.insert(&mut st.slots, m_a_watches_b, Some(b));
            st.monitors.insert(&mut st.slots, m_c_watches_a, Some(a));
        }
        assert_eq!(state.monitors.count(), 5);

        let mut retired_b = state
            .retire_with_reason(handle.shared.identity, b, 77)
            .unwrap();
        clear_monitors(&mut retired_b.monitors);
        drop(retired_b);
        assert_eq!(state.monitors.count(), 2);
        assert!(state.monitors.has_pending());
    }

    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn slot_pool_concurrent_spawn_retire_and_lockfree_metrics_stay_exact() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 256,
        messages: 512,
        requests: 64,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 4,
            capacity: 128,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    assert_eq!(handle.metrics().live_actors, 0);
    assert_eq!(handle.metrics().queued_messages, 0);

    std::thread::scope(|scope| {
        for _ in 0..4 {
            let h = handle.clone();
            let m = module.clone();
            scope.spawn(move || {
                for _ in 0..25 {
                    let pid = h.spawn(&m, limits).unwrap();
                    let _ = h.metrics();
                    h.stop(pid).unwrap();
                }
            });
        }
    });

    assert!(handle.drain(Duration::from_secs(5)).drained);
    assert_eq!(handle.metrics().live_actors, 0);
    assert_eq!(handle.metrics().queued_messages, 0);
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn spawn_child_clamps_defaults_and_honors_actor_spawn_policy() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 512,
        requests: 256,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 64,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let parent_pid = handle.spawn(&module, limits).unwrap();

    // Default child: limits clamped to bounded defaults. Its message quota is
    // its mailbox bound.
    let parent_mailbox = {
        let state = handle.shared.lock();
        state
            .actor(handle.shared.identity, parent_pid)
            .unwrap()
            .mailbox
            .clone()
    };
    let (default_child, _) = handle.shared.spawn_child(&module, &parent_mailbox).unwrap();
    {
        let state = handle.shared.lock();
        let child = state.actor(handle.shared.identity, default_child).unwrap();
        assert_eq!(child.account().limit().bytes, CHILD_DEFAULT_BYTES);
        assert_eq!(child.account().limit().messages, CHILD_DEFAULT_MESSAGES);
        assert_eq!(child.account().limit().requests, CHILD_DEFAULT_REQUESTS);
        assert_eq!(child.account().limit().processes, 1);
    }

    // Custom per-actor policy overrides the limits.
    let custom_limits = Resources {
        bytes: 2 << 20,
        processes: 1,
        messages: 32,
        requests: 12,
    };
    handle
        .set_actor_policy(
            &module,
            ActorSpawnPolicy {
                heap_records: None,
                limits: Some(custom_limits),
                outbound_tcp_policy: None,
            },
        )
        .unwrap();
    let (policy_child, _) = handle.shared.spawn_child(&module, &parent_mailbox).unwrap();
    {
        let state = handle.shared.lock();
        let child = state.actor(handle.shared.identity, policy_child).unwrap();
        assert_eq!(child.account().limit(), custom_limits);
    }

    drop((parent_mailbox, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn repeated_actor_spawn_and_exit_keeps_accounts_handles_and_ledger_bounded() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 128,
        messages: 512,
        requests: 128,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 64,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let bump = module.handler("Bump").unwrap();
    let get = module.handler("Get").unwrap();

    let mut max_steady_bytes = 0u64;
    let mut after_warmup_bytes = None;

    for round in 0..10 {
        let mut pids = Vec::with_capacity(16);
        for _ in 0..16 {
            let pid = handle.spawn(&module, limits).unwrap();
            let mut bump_req = handle
                .request(pid, &bump, &[1], 64, Duration::from_secs(3))
                .unwrap();
            assert_eq!(
                bump_req.wait(Duration::from_secs(3)).unwrap(),
                Some(RequestOutcome::Reply(1))
            );
            let mut req = handle
                .request(pid, &get, &[], 64, Duration::from_secs(3))
                .unwrap();
            assert_eq!(
                req.wait(Duration::from_secs(3)).unwrap(),
                Some(RequestOutcome::Reply(1))
            );
            pids.push(pid);
        }
        for pid in pids {
            handle.stop(pid).unwrap();
            wait_for_actor_retirement(&handle, pid);
        }
        let metrics = handle.metrics();
        assert_eq!(metrics.live_actors, 0, "round {round}: live actors leaked");
        assert_eq!(
            metrics.queued_messages, 0,
            "round {round}: queued messages leaked"
        );
        let t_used = tenant.used();
        let r_used = root.used();
        let ledger = crate::native_memory_ledger(&root);
        assert_eq!(t_used.processes, 0, "round {round}: processes leaked");
        assert_eq!(t_used.messages, 0, "round {round}: messages leaked");
        assert_eq!(t_used.requests, 0, "round {round}: requests leaked");
        assert_eq!(
            r_used.processes, 0,
            "round {round}: runtime processes leaked"
        );
        assert_eq!(r_used.messages, 0, "round {round}: runtime messages leaked");
        assert_eq!(r_used.requests, 0, "round {round}: runtime requests leaked");
        assert_eq!(ledger.runtime_ledger_bytes, r_used.bytes);
        max_steady_bytes = max_steady_bytes.max(t_used.bytes);
        // Shared worker stack pool warms lazily across the first few rounds,
        // then must stay bounded well below tenant limits without per-round growth.
        if round == 4 {
            after_warmup_bytes = Some(max_steady_bytes);
        } else if let Some(warmup_peak) = after_warmup_bytes {
            assert!(
                t_used.bytes <= warmup_peak + (512 << 10),
                "round {round}: tenant bytes grew unexpectedly past warmup peak ({} > {})",
                t_used.bytes,
                warmup_peak + (512 << 10)
            );
        }
    }

    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn child_heap_records_policy_allows_large_heaps_and_isolates_default_children() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 512,
        requests: 256,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 64,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();

    let mut manifest = module().manifest().clone();
    manifest.uses_heap = true;
    let heap_module = ScalarModule {
        inner: Arc::new(crate::module::ModuleData {
            routes: Default::default(),
            manifest,
            initializer: entry,
            entries: vec![entry as wings_abi::ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };

    // Policy rejects 0 and MAX_HEAP_RECORDS + 1.
    for invalid in [0usize, crate::MAX_HEAP_RECORDS + 1] {
        assert!(
            handle
                .set_actor_policy(
                    &heap_module,
                    ActorSpawnPolicy {
                        heap_records: Some(invalid),
                        limits: None,
                        outbound_tcp_policy: None,
                    },
                )
                .is_err(),
            "heap_records={invalid} must be rejected"
        );
    }

    // Spawn a parent with 4,096 heap records (> 1,024); unconfigured children
    // still clamp down to CHILD_HEAP_RECORDS (64) rather than inheriting 4,096.
    let parent_pid = handle.spawn_with_heap(&heap_module, limits, 4_096).unwrap();
    let parent_mailbox = {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, parent_pid).unwrap();
        assert_eq!(
            actor.mailbox.inner.heap_records().map(|n| n.get()),
            Some(4_096)
        );
        actor.mailbox.clone()
    };

    let (default_child, _) = handle
        .shared
        .spawn_child(&heap_module, &parent_mailbox)
        .unwrap();
    {
        let state = handle.shared.lock();
        let child = state.actor(handle.shared.identity, default_child).unwrap();
        assert_eq!(
            child.mailbox.inner.heap_records().map(|n| n.get()),
            Some(CHILD_HEAP_RECORDS as u32)
        );
    }

    // Explicit per-actor policy grants a child up to MAX_HEAP_RECORDS (65,536).
    handle
        .set_actor_policy(
            &heap_module,
            ActorSpawnPolicy {
                heap_records: Some(crate::MAX_HEAP_RECORDS),
                limits: None,
                outbound_tcp_policy: None,
            },
        )
        .unwrap();
    let (large_child, _) = handle
        .shared
        .spawn_child(&heap_module, &parent_mailbox)
        .unwrap();
    {
        let state = handle.shared.lock();
        let child = state.actor(handle.shared.identity, large_child).unwrap();
        assert_eq!(
            child.mailbox.inner.heap_records().map(|n| n.get()),
            Some(crate::MAX_HEAP_RECORDS as u32)
        );
    }

    drop((parent_mailbox, handle, scheduler, heap_module, tenant));
    assert_eq!(root.used(), Resources::default());
}
