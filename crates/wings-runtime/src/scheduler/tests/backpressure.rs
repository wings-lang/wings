use super::*;

unsafe extern "C" fn track_done(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Reply completion handler receives `(id, status, value)` and valid `context`.
    let value = unsafe { *arguments.add(2) };
    // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + 1_000 + value,
            reply: 0,
        };
    }
    wings_abi::STATUS_OK
}

unsafe extern "C" fn track_down(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Monitor down handler receives `(pid, reason)` and valid `context`.
    let reason = unsafe { *arguments.add(1) };
    // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + 10_000 + reason,
            reply: 0,
        };
    }
    wings_abi::STATUS_OK
}

unsafe extern "C" fn read_state(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime invokes `ScalarEntry` with a valid, exclusive `context`.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        };
    }
    wings_abi::STATUS_OK
}

fn tracking_module() -> ScalarModule {
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "Down".into(),
        kind: wings_abi::HandlerKind::Down,
        parameters: vec![
            ("pid".into(), ValueType::Pid),
            ("reason".into(), ValueType::Int),
        ],
        reply: None,
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    });
    let mut entries = data.entries.to_vec();
    entries[0] = track_done;
    entries[3] = read_state;
    entries.push(track_down);
    data.entries = entries.into_boxed_slice();
    data.manifest.validate().unwrap();
    module
}

fn fill_first_chunk(
    state: &mut State,
    identity: u64,
    pid: SchedulerPid,
    drop_handler: &HandlerId,
) -> ResourceAccount {
    {
        let actor = state.actor_mut(identity, pid).unwrap();
        for seq in 0..mailbox::MAILBOX_CHUNK_SIZE {
            let msg = envelope(
                actor,
                drop_handler,
                &[],
                seq as u64,
                ListPayload::default(),
                BytePayload::default(),
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(msg).unwrap();
        }
    }
    state.actor(identity, pid).unwrap().account().clone()
}

fn pin_remaining_bytes(account: &ResourceAccount) -> Reservation {
    let remaining = account.limit().bytes - account.used().bytes;
    account
        .reserve(Resources {
            bytes: remaining - 16,
            ..Resources::default()
        })
        .unwrap()
}

fn wait_for_state(
    handle: &SchedulerHandle,
    pid: SchedulerPid,
    read: &HandlerId,
    expected: i64,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        let mut req = handle
            .request(pid, read, &[], 64, Duration::from_secs(5))
            .unwrap();
        if req.wait(Duration::from_secs(5)).unwrap() == Some(RequestOutcome::Reply(expected)) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for actor state {expected}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn request_completion_backpressure_backs_off_and_delivers_once_on_relief() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 4096,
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
            lock_statistics: true,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = tracking_module();
    let drop_handler = module.handler("Drop").unwrap();
    let done = module.handler("Done").unwrap();
    let read = module.handler("Read").unwrap();
    let healthy = handle.spawn(&module, limits).unwrap();
    let tight = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid = handle.spawn(&module, tight).unwrap();

    let (account, pin) = {
        let mut state = handle.shared.lock();
        let account = fill_first_chunk(&mut state, handle.shared.identity, pid, &drop_handler);
        state.requests.test_with_slot_mut(0, |slot| {
            slot.pending = Some(Pending {
                owner: pid,
                target: pid,
                capability: 17,
                deadline: Instant::now() + Duration::from_secs(60),
                outcome: Some(RequestOutcome::Reply(42)),
                publisher: false,
                delivering: false,
                owner_retired: false,
                completion: Some(Completion {
                    io_cancel: None,
                    owner_account: account.clone(),
                    handler: done.clone(),
                    max_steps: 128,
                    charge: account
                        .reserve(Resources {
                            messages: 1,
                            bytes: std::mem::size_of::<Envelope>() as u64,
                            ..Resources::default()
                        })
                        .unwrap(),
                    context: None,
                }),
                created_ns: 0,
                _charge: account
                    .reserve(Resources {
                        requests: 1,
                        ..Resources::default()
                    })
                    .unwrap(),
            });
        });
        let pin = pin_remaining_bytes(&account);
        state.maintain(handle.shared.identity);
        assert_eq!(state.requests.test_ready_total(), 1);
        assert_eq!(state.requests.test_completions_pending(), 1);
        handle.shared.publish_signal(&mut state);
        (account, pin)
    };

    // Wait briefly so exponential backoff settles, then verify workers do not
    // busy-spin on `WAKE_GLOBAL_BIT` while an unrelated healthy actor stays responsive.
    std::thread::sleep(Duration::from_millis(20));
    let before = handle.lock_statistics(0).unwrap().unwrap().claim;
    std::thread::sleep(Duration::from_millis(120));
    let after = handle.lock_statistics(0).unwrap().unwrap().claim;
    let delta = after.acquisitions - before.acquisitions;
    assert!(
        delta < 50,
        "expected bounded backoff retries under request backpressure, got {delta} claim lock acquisitions in 120ms"
    );

    for _ in 0..10 {
        let mut req = handle
            .request(healthy, &read, &[], 64, Duration::from_secs(2))
            .unwrap();
        assert_eq!(
            req.wait(Duration::from_secs(2)).unwrap(),
            Some(RequestOutcome::Reply(0))
        );
    }

    // Relieve backpressure without sending any extra message to `pid`.
    drop(pin);
    let deadline = Instant::now() + Duration::from_secs(2);
    while handle.shared.requests.test_ready_total() != 0
        || handle.shared.requests.test_completions_pending() != 0
    {
        assert!(
            Instant::now() < deadline,
            "request completion did not recover after backpressure relief"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // Completion must execute exactly once (`1000 + 42`).
    wait_for_state(&handle, pid, &read, 1_042, Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(20));
    let mut check = handle
        .request(pid, &read, &[], 64, Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        check.wait(Duration::from_secs(2)).unwrap(),
        Some(RequestOutcome::Reply(1_042))
    );

    handle.stop(pid).unwrap();
    handle.stop(healthy).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((check, account, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn monitor_backpressure_backs_off_and_delivers_once_on_relief() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 4096,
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
            lock_statistics: true,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = tracking_module();
    let drop_handler = module.handler("Drop").unwrap();
    let down = module.handler("Down").unwrap();
    let read = module.handler("Read").unwrap();
    let tight = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let watcher = handle.spawn(&module, tight).unwrap();

    let (account, pin) = {
        let mut state = handle.shared.lock();
        let account = fill_first_chunk(&mut state, handle.shared.identity, watcher, &drop_handler);
        let entry = Box::new(MonitorEntry {
            id: state.monitors.alloc_id(),
            owner: watcher,
            target_capability: 99,
            handler_index: down.index,
            fast_eligible: false,
            max_steps: 128,
            reason: Some(7),
            envelope_charge: account
                .reserve_envelope(std::mem::size_of::<Envelope>() as u64)
                .unwrap(),
            _node_charge: account
                .reserve(Resources {
                    bytes: std::mem::size_of::<MonitorEntry>() as u64,
                    ..Resources::default()
                })
                .unwrap(),
            next: None,
        });
        let pin = pin_remaining_bytes(&account);
        let state_ref = &mut *state;
        state_ref.monitors.insert(&mut state_ref.slots, entry, None);
        state.maintain(handle.shared.identity);
        assert_eq!(state.monitors.pending_count(), 1);
        handle.shared.publish_signal(&mut state);
        (account, pin)
    };

    std::thread::sleep(Duration::from_millis(20));
    let before = handle.lock_statistics(0).unwrap().unwrap().claim;
    std::thread::sleep(Duration::from_millis(120));
    let after = handle.lock_statistics(0).unwrap().unwrap().claim;
    let delta = after.acquisitions - before.acquisitions;
    assert!(
        delta < 50,
        "expected bounded backoff retries under monitor backpressure, got {delta} claim lock acquisitions in 120ms"
    );
    assert_eq!(handle.shared.lock().monitors.pending_count(), 1);

    // Relieve backpressure without sending any extra message to `watcher`.
    drop(pin);
    let deadline = Instant::now() + Duration::from_secs(2);
    while handle.shared.lock().monitors.pending_count() != 0 {
        assert!(
            Instant::now() < deadline,
            "monitor notification did not recover after backpressure relief"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // Monitor down handler must execute exactly once (`10_000 + 7`).
    wait_for_state(&handle, watcher, &read, 10_007, Duration::from_secs(2));
    std::thread::sleep(Duration::from_millis(20));
    let mut check = handle
        .request(watcher, &read, &[], 64, Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        check.wait(Duration::from_secs(2)).unwrap(),
        Some(RequestOutcome::Reply(10_007))
    );

    handle.stop(watcher).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((check, account, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn backpressure_backoff_does_not_mask_fresh_deferred_completion() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 4096,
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
    let module = tracking_module();
    let drop_handler = module.handler("Drop").unwrap();
    let done = module.handler("Done").unwrap();
    let read = module.handler("Read").unwrap();
    let tight = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let blocked = handle.spawn(&module, tight).unwrap();
    let healthy = handle.spawn(&module, limits).unwrap();

    let (blocked_account, healthy_account, pin) = {
        let mut state = handle.shared.lock();
        let blocked_account =
            fill_first_chunk(&mut state, handle.shared.identity, blocked, &drop_handler);
        let healthy_account = state
            .actor(handle.shared.identity, healthy)
            .unwrap()
            .account()
            .clone();
        state.requests.test_with_slot_mut(0, |slot| {
            slot.pending = Some(Pending {
                owner: blocked,
                target: blocked,
                capability: 17,
                deadline: Instant::now() + Duration::from_secs(60),
                outcome: Some(RequestOutcome::Reply(5)),
                publisher: false,
                delivering: false,
                owner_retired: false,
                completion: Some(Completion {
                    io_cancel: None,
                    owner_account: blocked_account.clone(),
                    handler: done.clone(),
                    max_steps: 128,
                    charge: blocked_account
                        .reserve(Resources {
                            messages: 1,
                            bytes: std::mem::size_of::<Envelope>() as u64,
                            ..Resources::default()
                        })
                        .unwrap(),
                    context: None,
                }),
                created_ns: 0,
                _charge: blocked_account
                    .reserve(Resources {
                        requests: 1,
                        ..Resources::default()
                    })
                    .unwrap(),
            });
        });
        let pin = pin_remaining_bytes(&blocked_account);
        state.maintain(handle.shared.identity);
        handle.shared.publish_signal(&mut state);
        (blocked_account, healthy_account, pin)
    };

    // Let `blocked` arm retry backoff, then inject a fresh deferred completion for `healthy`.
    std::thread::sleep(Duration::from_millis(20));
    {
        let state = handle.shared.lock();
        state.requests.test_with_slot_mut(1, |slot| {
            slot.pending = Some(Pending {
                owner: healthy,
                target: healthy,
                capability: 18,
                deadline: Instant::now() + Duration::from_secs(60),
                outcome: Some(RequestOutcome::Reply(9)),
                publisher: false,
                delivering: false,
                owner_retired: false,
                completion: Some(Completion {
                    io_cancel: None,
                    owner_account: healthy_account.clone(),
                    handler: done.clone(),
                    max_steps: 128,
                    charge: healthy_account
                        .reserve(Resources {
                            messages: 1,
                            bytes: std::mem::size_of::<Envelope>() as u64,
                            ..Resources::default()
                        })
                        .unwrap(),
                    context: None,
                }),
                created_ns: 0,
                _charge: healthy_account
                    .reserve(Resources {
                        requests: 1,
                        ..Resources::default()
                    })
                    .unwrap(),
            });
        });
    }
    handle.shared.flag_deferred_request();

    wait_for_state(&handle, healthy, &read, 1_009, Duration::from_secs(2));
    assert_eq!(handle.shared.requests.test_ready_total(), 1);

    drop(pin);
    wait_for_state(&handle, blocked, &read, 1_005, Duration::from_secs(2));
    assert_eq!(handle.shared.requests.test_ready_total(), 0);
    assert_eq!(handle.shared.requests.test_completions_pending(), 0);

    handle.stop(blocked).unwrap();
    handle.stop(healthy).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((
        blocked_account,
        healthy_account,
        handle,
        scheduler,
        module,
        tenant,
    ));
    assert_eq!(root.used(), Resources::default());
}
