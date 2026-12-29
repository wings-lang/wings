use super::*;

#[test]
fn sharded_timer_hub_delivers_send_after_without_global_lock() {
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
    let add = module.handler("Add").unwrap();
    let get = module.handler("Get").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let pool = StackPool::new(1, 1).unwrap();

    // Hold global Mutex<State> while scheduling and harvesting a 0ms timer.
    let state_guard = handle.shared.lock();
    let (status, _) = handle.shared.effect(
        pid,
        crate::execution::ProcessEffect {
            operation: wings_abi::DecodedEffectOp::plain(wings_abi::EffectOp::SendAfterSelf),
            target: 0,
            handler: add.index,
            callback: 0,
            timeout_ms: 0,
            arguments: MessageArguments::from_inline(&[42]),
            context: None,
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
            record: None,
        },
        64,
        &pool,
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    drop(state_guard);

    let mut req = handle
        .request(pid, &get, &[], 64, Duration::from_secs(5))
        .unwrap();
    let outcome = req.wait(Duration::from_secs(5)).unwrap();
    assert_eq!(outcome, Some(RequestOutcome::Reply(42)));
    drop((outcome, req, pool, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn drain_reports_delayed_messages_until_they_have_run() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 1,
        messages: 8,
        requests: 2,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let pool = StackPool::new(1, 1).unwrap();
    let (status, _) = handle.shared.effect(
        pid,
        crate::execution::ProcessEffect {
            operation: wings_abi::DecodedEffectOp::plain(wings_abi::EffectOp::SendAfterSelf),
            target: 0,
            handler: add.index,
            callback: 0,
            timeout_ms: 250,
            arguments: MessageArguments::from_inline(&[42]),
            context: None,
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
            record: None,
        },
        64,
        &pool,
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    let timed_out = handle.drain(Duration::ZERO);
    assert!(!timed_out.drained);
    assert_eq!(timed_out.remaining_timers, 1);
    assert_eq!(timed_out.remaining_queued, 0);
    let finished = handle.drain(Duration::from_secs(2));
    assert!(finished.drained, "{finished:?}");
    assert_eq!(finished.remaining_timers, 0);
    assert_eq!(handle.snapshot(pid).unwrap().committed_state, Some(42));
    drop((pool, handle, scheduler, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn due_timer_runs_before_hot_mailbox_finishes_fused_batches() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    static RELEASE: AtomicBool = AtomicBool::new(false);
    static COMPLETED: AtomicUsize = AtomicUsize::new(0);
    static AT_TIMER: AtomicUsize = AtomicUsize::new(usize::MAX);

    unsafe extern "C" fn work(
        state: i64,
        operation: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        match operation {
            0 => {
                STARTED.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(2);
                while !RELEASE.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_micros(100));
                }
            }
            1 => {
                COMPLETED.fetch_add(1, Ordering::Relaxed);
            }
            _ => AT_TIMER.store(COMPLETED.load(Ordering::Relaxed), Ordering::Release),
        }
        // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
        unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
        wings_abi::STATUS_OK
    }

    let backlog = 192;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: 256,
        requests: 2,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    let work_handler = module.handler("Drop").unwrap().index;
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers[work_handler]
        .parameters
        .push(("operation".into(), ValueType::Int));
    data.entries[work_handler] = work;
    let handler = module.handler("Drop").unwrap();
    let hot = handle.spawn(&module, limits).unwrap();
    let target = handle.spawn(&module, limits).unwrap();
    let wait_until = |ready: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !ready() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_micros(100));
        }
        assert!(ready());
    };
    handle.send(hot, &handler, &[0], 64).unwrap();
    wait_until(&|| STARTED.load(Ordering::Acquire));
    for _ in 0..backlog {
        handle.send(hot, &handler, &[1], 64).unwrap();
    }
    let pool = StackPool::new(1, 1).unwrap();
    let (status, _) = handle.shared.effect(
        target,
        crate::execution::ProcessEffect {
            operation: wings_abi::DecodedEffectOp::plain(wings_abi::EffectOp::SendAfterSelf),
            target: 0,
            handler: work_handler,
            callback: 0,
            timeout_ms: 1,
            arguments: MessageArguments::from_inline(&[2]),
            context: None,
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
            record: None,
        },
        64,
        &pool,
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    wait_until(&|| handle.shared.run_queues.timer_due());
    RELEASE.store(true, Ordering::Release);
    wait_until(&|| AT_TIMER.load(Ordering::Acquire) != usize::MAX);
    assert!(AT_TIMER.load(Ordering::Acquire) < backlog);
}

#[test]
fn indexed_timer_wheel_drains_single_target_across_bucket_overflow_and_ready_preserving_fifo() {
    let limits = Resources {
        bytes: 8 << 20,
        processes: 8,
        messages: 128,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let proc_account = tenant.process_accounted(limits).unwrap();
    let replies = ReplyTable::new(&tenant, 4).unwrap();

    let mut wheel = timing_wheel::TimerWheel::new();
    let base = Instant::now();
    let pid_a = SchedulerPid {
        scheduler: 1,
        slot: 0,
        generation: 1,
    };
    let pid_b = SchedulerPid {
        scheduler: 1,
        slot: 1,
        generation: 1,
    };
    let pid_c = SchedulerPid {
        scheduler: 1,
        slot: 2,
        generation: 1,
    };

    let make_entry = |target: SchedulerPid, offset_ms: u64, seq: u64| {
        let charge_bytes = proc_account
            .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
            .unwrap();
        let env = Envelope::from_parts(
            0,
            true,
            &[seq as i64],
            32,
            None,
            Reply::NONE,
            EnvelopeAccounting::message(charge_bytes),
        )
        .unwrap();
        let node_charge = proc_account
            .reserve(Resources {
                bytes: 64,
                ..Resources::default()
            })
            .unwrap();
        TimerEntry(ScheduledTimer {
            owner: target,
            target,
            deadline: base + Duration::from_millis(offset_ms),
            seq,
            envelope: Some(env),
            account: proc_account.clone(),
            replies: replies.clone(),
            _node_charge: node_charge,
            retries: 0,
        })
    };

    wheel.push(make_entry(pid_a, 10, 1));
    wheel.push(make_entry(pid_b, 5, 2));
    wheel.push(make_entry(pid_b, 120, 3));
    wheel.push(make_entry(pid_c, 10, 4));
    wheel.push(make_entry(pid_b, 240, 5));
    wheel.push(make_entry(pid_a, 180, 6));
    wheel.push(make_entry(pid_c, 300, 7));
    wheel.push(make_entry(pid_b, 20, 8));

    let mut drained_b = Vec::new();
    wheel.drain_for_target(pid_b, &mut drained_b);
    assert_eq!(drained_b.len(), 4);
    clear_timers(&mut drained_b);
    assert_eq!(wheel.len(), 4);

    wheel.drain_for_target(pid_b, &mut drained_b);
    assert!(drained_b.is_empty());

    let mut fired = Vec::new();
    let far_future = base + Duration::from_millis(500);
    wheel.pop_due_into(far_future, &mut fired);
    let fired_seqs: Vec<_> = fired.iter().map(|entry| entry.0.seq).collect();
    clear_timers(&mut fired);
    assert_eq!(fired_seqs, vec![1, 4, 6, 7]);
    assert_eq!(wheel.len(), 0);
    assert!(wheel.next_deadline().is_none());

    drop((wheel, replies, proc_account, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn try_send_after_rejection_codes_and_refunds_match_across_self_same_and_cross_actor() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 32,
        requests: 8,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            max_timers: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let same_mod = crate::tests::module();
    let other_mod = crate::tests::module();
    handle
        .register_modules(&[same_mod.clone(), other_mod.clone()])
        .unwrap();
    let add_same = same_mod.handler("Add").unwrap();
    let add_other = other_mod.handler("Add").unwrap();

    let proc_limits = Resources {
        bytes: 1 << 20,
        processes: 1,
        messages: 32,
        requests: 8,
    };
    let sender = handle.spawn(&same_mod, proc_limits).unwrap();
    let same_target = handle.spawn(&same_mod, proc_limits).unwrap();
    let cross_target = handle.spawn(&other_mod, proc_limits).unwrap();
    let dead_target = handle.spawn(&other_mod, proc_limits).unwrap();
    let cap_of = |pid: SchedulerPid| {
        handle
            .shared
            .lock()
            .actor(handle.shared.identity, pid)
            .unwrap()
            .capability()
    };
    let dead_cap = cap_of(dead_target);
    handle.stop(dead_target).unwrap();
    while handle.snapshot(dead_target).is_ok() {
        std::thread::sleep(Duration::from_millis(1));
    }

    let same_cap = cap_of(same_target);
    let cross_cap = cap_of(cross_target);
    let cross_handler = wings_abi::encode_actor_handler(1, add_other.index).unwrap() as usize;
    let pool = StackPool::new(1, 1).unwrap();

    let make_effect = |op: wings_abi::EffectOp, target: i64, handler: usize, timeout_ms: i64| {
        crate::execution::ProcessEffect {
            operation: wings_abi::DecodedEffectOp { op, is_try: true },
            target,
            handler,
            callback: 0,
            timeout_ms,
            arguments: MessageArguments::from_inline(&[1]),
            context: None,
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
            record: None,
        }
    };

    let cases = [
        (
            wings_abi::EffectOp::SendAfterSelf,
            0i64,
            add_same.index,
            sender,
        ),
        (
            wings_abi::EffectOp::SendAfter,
            same_cap,
            add_same.index,
            same_target,
        ),
        (
            wings_abi::EffectOp::SendAfterActor,
            cross_cap,
            cross_handler,
            cross_target,
        ),
    ];

    // 1. Invalid timeout -> SUBMIT_REJECT_OTHER, no timer slot or quota consumed.
    for &(op, target_cap, handler_idx, _) in &cases {
        let (status, code) = handle.shared.effect(
            sender,
            make_effect(op, target_cap, handler_idx, -1),
            64,
            &pool,
        );
        assert_eq!(status, wings_abi::STATUS_OK);
        assert_eq!(code, wings_abi::SUBMIT_REJECT_OTHER);
        assert_eq!(handle.shared.timers.pending_count(), 0);
    }

    // 2. Dead target -> SUBMIT_REJECT_TARGET_DEAD for both SendAfter and SendAfterActor.
    for &(op, handler_idx) in &[
        (wings_abi::EffectOp::SendAfter, add_same.index),
        (wings_abi::EffectOp::SendAfterActor, cross_handler),
    ] {
        let (status, code) = handle.shared.effect(
            sender,
            make_effect(op, dead_cap, handler_idx, 1_000),
            64,
            &pool,
        );
        assert_eq!(status, wings_abi::STATUS_OK);
        assert_eq!(code, wings_abi::SUBMIT_REJECT_TARGET_DEAD);
        assert_eq!(handle.shared.timers.pending_count(), 0);
    }

    // 3. Target resource exhaustion -> SUBMIT_REJECT_TARGET_FULL across self/same/cross,
    //    and timer slot is refunded immediately.
    for &(op, target_cap, handler_idx, target_pid) in &cases {
        let target_account = {
            let state = handle.shared.lock();
            state
                .actor(handle.shared.identity, target_pid)
                .unwrap()
                .account()
                .clone()
        };
        let avail = target_account.limit().bytes - target_account.used().bytes;
        let guard = target_account
            .reserve(Resources {
                bytes: avail,
                ..Resources::default()
            })
            .unwrap();
        let (status, code) = handle.shared.effect(
            sender,
            make_effect(op, target_cap, handler_idx, 1_000),
            64,
            &pool,
        );
        assert_eq!(status, wings_abi::STATUS_OK);
        assert_eq!(code, wings_abi::SUBMIT_REJECT_TARGET_FULL, "op={op:?}");
        assert_eq!(handle.shared.timers.pending_count(), 0);
        drop(guard);
    }

    // 4. Timer slot table exhausted (max_timers = 1) -> SUBMIT_REJECT_LOCAL_QUOTA across all three.
    let (status, timer_handle) = handle.shared.effect(
        sender,
        make_effect(
            wings_abi::EffectOp::SendAfterSelf,
            0,
            add_same.index,
            60_000,
        ),
        64,
        &pool,
    );
    assert_eq!(status, wings_abi::STATUS_OK);
    assert!(timer_handle > 0);
    assert_eq!(handle.shared.timers.pending_count(), 1);

    for &(op, target_cap, handler_idx, _) in &cases {
        let (status, code) = handle.shared.effect(
            sender,
            make_effect(op, target_cap, handler_idx, 1_000),
            64,
            &pool,
        );
        assert_eq!(status, wings_abi::STATUS_OK);
        assert_eq!(code, wings_abi::SUBMIT_REJECT_LOCAL_QUOTA, "op={op:?}");
        assert_eq!(handle.shared.timers.pending_count(), 1);
    }

    let (cancel_status, cancelled) = handle.shared.effect(
        sender,
        crate::execution::ProcessEffect {
            operation: wings_abi::DecodedEffectOp::plain(wings_abi::EffectOp::CancelTimer),
            target: timer_handle,
            handler: 0,
            callback: 0,
            timeout_ms: 0,
            arguments: MessageArguments::default(),
            context: None,
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
            record: None,
        },
        64,
        &pool,
    );
    assert_eq!(cancel_status, wings_abi::STATUS_OK);
    assert_eq!(cancelled, 1);
    assert_eq!(handle.shared.timers.pending_count(), 0);

    drop((pool, handle, scheduler, same_mod, other_mod, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn send_after_actor_uses_fast_path_and_earlier_timers_wake_one_worker() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 8,
        messages: 64,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 4,
            capacity: 8,
            requests: 16,
            max_timers: 64,
            max_spin: Duration::ZERO,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mod_a = crate::tests::module();
    let mod_b = crate::tests::module();
    handle
        .register_modules(&[mod_a.clone(), mod_b.clone()])
        .unwrap();
    let add_a = mod_a.handler("Add").unwrap();
    let add_b = mod_b.handler("Add").unwrap();
    let get_b = mod_b.handler("Get").unwrap();

    let proc_limits = Resources {
        bytes: 4 << 20,
        processes: 1,
        messages: 32,
        requests: 8,
    };
    let sender = handle.spawn(&mod_a, proc_limits).unwrap();
    let same_target = handle.spawn(&mod_a, proc_limits).unwrap();
    let cross_target = handle.spawn(&mod_b, proc_limits).unwrap();
    let cap_of = |pid: SchedulerPid| {
        handle
            .shared
            .lock()
            .actor(handle.shared.identity, pid)
            .unwrap()
            .capability()
    };
    let same_cap = cap_of(same_target);
    let cross_cap = cap_of(cross_target);
    let cross_handler = wings_abi::encode_actor_handler(1, add_b.index).unwrap() as usize;
    let wrong_module_handler = wings_abi::encode_actor_handler(0, add_a.index).unwrap() as usize;
    let unknown_actor_handler = wings_abi::encode_actor_handler(9, add_a.index).unwrap() as usize;
    let pool = StackPool::new(1, 1).unwrap();

    let make_effect = |op: wings_abi::EffectOp,
                       is_try: bool,
                       target: i64,
                       handler: usize,
                       timeout_ms: i64,
                       arg: i64| {
        crate::execution::ProcessEffect {
            operation: wings_abi::DecodedEffectOp { op, is_try },
            target,
            handler,
            callback: 0,
            timeout_ms,
            arguments: MessageArguments::from_inline(&[arg]),
            context: None,
            lists: ListPayload::default(),
            bytes: BytePayload::default(),
            record: None,
        }
    };

    // 1. Cross-actor SendAfterActor executes lock-free while global Mutex<State> is held,
    //    and rejects invalid actor index / module mismatch without consuming timer slots.
    let state_guard = handle.shared.lock();
    let (st, code) = handle.shared.effect(
        sender,
        make_effect(
            wings_abi::EffectOp::SendAfterActor,
            true,
            cross_cap,
            wrong_module_handler,
            1_000,
            1,
        ),
        64,
        &pool,
    );
    assert_eq!(
        (st, code),
        (wings_abi::STATUS_OK, wings_abi::SUBMIT_REJECT_OTHER)
    );
    let (st, code) = handle.shared.effect(
        sender,
        make_effect(
            wings_abi::EffectOp::SendAfterActor,
            true,
            cross_cap,
            unknown_actor_handler,
            1_000,
            1,
        ),
        64,
        &pool,
    );
    assert_eq!(
        (st, code),
        (wings_abi::STATUS_OK, wings_abi::SUBMIT_REJECT_OTHER)
    );
    assert_eq!(handle.shared.timers.pending_count(), 0);

    let (st, th_zero) = handle.shared.effect(
        sender,
        make_effect(
            wings_abi::EffectOp::SendAfterActor,
            false,
            cross_cap,
            cross_handler,
            0,
            17,
        ),
        64,
        &pool,
    );
    assert_eq!(st, wings_abi::STATUS_OK);
    assert!(th_zero > 0);
    drop(state_guard);

    let mut req = handle
        .request(cross_target, &get_b, &[], 64, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(17))
    );

    // 2. Wait once while completely idle (no active timers or requests) until
    //    all 4 workers are parked, then submit three strictly earlier <50ms
    //    timers back-to-back. Each wakes at most one worker (never all 4), and
    //    the earliest cross-actor timer fires promptly.
    let dl = Instant::now() + Duration::from_secs(5);
    loop {
        if handle.shared.run_queues.changed.parked_mask().count_ones() == 4 {
            break;
        }
        assert!(
            Instant::now() < dl,
            "workers did not all park: parked={}",
            handle.shared.run_queues.changed.parked_mask().count_ones()
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    let u0 = handle.shared.run_queues.changed.unpark_count();
    let (st, th1) = handle.shared.effect(
        sender,
        make_effect(
            wings_abi::EffectOp::SendAfterSelf,
            false,
            0,
            add_a.index,
            48,
            1,
        ),
        64,
        &pool,
    );
    assert_eq!(st, wings_abi::STATUS_OK);
    assert_eq!(handle.shared.run_queues.changed.unpark_count() - u0, 1);

    let u1 = handle.shared.run_queues.changed.unpark_count();
    let (st, th2) = handle.shared.effect(
        sender,
        make_effect(
            wings_abi::EffectOp::SendAfter,
            false,
            same_cap,
            add_a.index,
            40,
            1,
        ),
        64,
        &pool,
    );
    assert_eq!(st, wings_abi::STATUS_OK);
    assert!(handle.shared.run_queues.changed.unpark_count() - u1 <= 1);

    let u2 = handle.shared.run_queues.changed.unpark_count();
    let (st, _th3) = handle.shared.effect(
        sender,
        make_effect(
            wings_abi::EffectOp::SendAfterActor,
            false,
            cross_cap,
            cross_handler,
            20,
            25,
        ),
        64,
        &pool,
    );
    assert_eq!(st, wings_abi::STATUS_OK);
    assert!(handle.shared.run_queues.changed.unpark_count() - u2 <= 1);

    // Cancel the two longer timers (harmless if already fired on a slow runner)
    // and confirm the 20ms cross-actor timer delivers to cross_target.
    for th in [th1, th2] {
        let (cst, _) = handle.shared.effect(
            sender,
            crate::execution::ProcessEffect {
                operation: wings_abi::DecodedEffectOp::plain(wings_abi::EffectOp::CancelTimer),
                target: th,
                handler: 0,
                callback: 0,
                timeout_ms: 0,
                arguments: MessageArguments::default(),
                context: None,
                lists: ListPayload::default(),
                bytes: BytePayload::default(),
                record: None,
            },
            64,
            &pool,
        );
        assert_eq!(cst, wings_abi::STATUS_OK);
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    while handle.snapshot(cross_target).unwrap().committed_state != Some(42)
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        handle.snapshot(cross_target).unwrap().committed_state,
        Some(42)
    );
    assert!(handle.drain(Duration::from_secs(2)).drained);
    assert_eq!(handle.shared.timers.pending_count(), 0);

    drop((req, pool, handle, scheduler, mod_a, mod_b, tenant));
    assert_eq!(root.used(), Resources::default());
}
