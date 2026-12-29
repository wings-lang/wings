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
