use super::*;

#[test]
fn scheduler_message_validation_rejects_forged_reference_masks_and_completion_phase() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: 4,
        requests: 2,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, limits).unwrap();
    let state = handle.shared.lock();
    let actor = state.actor(handle.shared.identity, pid).unwrap();
    let store = module.handler("Store").unwrap();
    let arguments = [7, 0];
    let lists = ListPayload {
        mask: 2,
        ..ListPayload::default()
    };
    let budget = crate::MessageTransferBudget::default();
    assert!(
        validate(
            actor,
            &store,
            &arguments,
            false,
            &lists,
            &BytePayload::default(),
            budget
        )
        .is_ok()
    );
    for mask in [0, 1, 3, u64::MAX] {
        let invalid = ListPayload {
            mask,
            ..lists.clone()
        };
        assert!(
            validate(
                actor,
                &store,
                &arguments,
                false,
                &invalid,
                &BytePayload::default(),
                budget
            )
            .is_err()
        );
    }
    assert!(
        validate(
            actor,
            &store,
            &[7, -1],
            false,
            &lists,
            &BytePayload::default(),
            budget
        )
        .is_err()
    );
    assert!(
        validate(
            actor,
            &module.handler("Done").unwrap(),
            &[1, 0, 2],
            false,
            &ListPayload::default(),
            &BytePayload::default(),
            budget
        )
        .is_err()
    );
    assert!(
        validate(
            actor,
            &module.handler("Done").unwrap(),
            &[1, 0, 2],
            true,
            &ListPayload::default(),
            &BytePayload::default(),
            budget
        )
        .is_ok()
    );
    drop(state);
    drop((scheduler, handle, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn scheduler_byte_envelopes_validate_mixed_masks_transfer_and_rollback_before_publish() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 4,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let source = tenant.process_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    Arc::get_mut(&mut module.inner).unwrap().manifest.handlers[1].parameters = vec![
        ("first".into(), ValueType::BytesRef),
        ("flag".into(), ValueType::Bool),
        ("scalar".into(), ValueType::Int),
        ("list".into(), ValueType::ListRef(0)),
        ("last".into(), ValueType::BytesRef),
    ];
    let store = module.handler("Store").unwrap();
    let mut quota = limits;
    quota.bytes = 1 << 20;
    // One queued message fills the process message quota.
    quota.messages = 1;
    let pid = handle.spawn(&module, quota).unwrap();
    let arguments = [
        ListPayload::encode(0, 4),
        1,
        7,
        ListPayload::encode(0, 2),
        ListPayload::encode(4, 4),
    ];
    assert!(handle.send(pid, &store, &arguments, 4096).is_err());
    let mut lists = ListPayload {
        mask: 8,
        ..ListPayload::default()
    };
    lists.values.len = 2;
    let mut state = handle.shared.lock();
    let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
    let mut bytes = BytePayload::new(&source, 17, 8).unwrap();
    bytes.data.extend_from_slice(b"abcdefgh");
    let budget = crate::MessageTransferBudget::default();
    assert!(validate(actor, &store, &arguments, false, &lists, &bytes, budget).is_ok());
    for mask in [0, 1, 9, 17] {
        let invalid = ListPayload {
            mask,
            ..lists.clone()
        };
        assert!(validate(actor, &store, &arguments, false, &invalid, &bytes, budget).is_err());
    }
    let filler = actor
        .account()
        .reserve(Resources {
            bytes: quota.bytes - actor.account().used().bytes,
            ..Resources::default()
        })
        .unwrap();
    let baseline = root.used();
    assert!(
        envelope(
            actor,
            &store,
            &arguments,
            4096,
            lists.clone(),
            bytes,
            Reply::NONE
        )
        .is_err()
    );
    assert_eq!(root.used().bytes, baseline.bytes - 8);
    assert_eq!(actor.mailbox.queued(), 0);
    assert_eq!(source.used(), Resources::default());
    drop(filler);
    let actor_baseline = actor.account().used();
    let mut bytes = BytePayload::new(&source, 17, 8).unwrap();
    bytes.data.extend_from_slice(b"abcdefgh");
    let message = envelope(
        actor,
        &store,
        &arguments,
        4096,
        lists.clone(),
        bytes,
        Reply::NONE,
    )
    .unwrap();
    actor.mailbox.push(message).unwrap();
    assert_eq!(source.used(), Resources::default());
    assert_eq!(
        actor.account().used().bytes,
        actor_baseline.bytes
            + 8
            + std::mem::size_of::<Envelope>() as u64
            + MessageArguments::overflow_bytes(arguments.len())
    );
    let baseline = root.used();
    let mut bytes = BytePayload::new(&source, 17, 8).unwrap();
    bytes.data.extend_from_slice(b"ijklmnop");
    assert!(envelope(actor, &store, &arguments, 4096, lists, bytes, Reply::NONE).is_err());
    assert_eq!(root.used(), baseline);
    assert_eq!(
        actor.mailbox.with_slot0_bytes(|data| data.to_vec()),
        b"abcdefgh"
    );
    drop(state);
    handle.stop(pid).unwrap();
    assert_eq!(tenant.used().messages, 0);
    drop((source, handle, scheduler, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn batched_fast_messages_refund_merged_envelope_charges() {
    for workers in [1, 2] {
        for round in 0..32 {
            let limits = Resources {
                bytes: 32 << 20,
                processes: 4,
                messages: 1024,
                requests: 8,
            };
            let root = ResourceAccount::runtime(limits);
            let tenant = root.tenant_accounted(limits).unwrap();
            let scheduler = Scheduler::new(
                &tenant,
                SchedulerConfig {
                    workers,
                    capacity: 2,
                    requests: 2,
                    ..SchedulerConfig::default()
                },
            )
            .unwrap();
            let handle = scheduler.handle();
            let module = crate::tests::module();
            let pid = handle.spawn(&module, limits).unwrap();
            let account = handle
                .shared
                .lock()
                .actor(handle.shared.identity, pid)
                .unwrap()
                .account()
                .clone();
            let baseline = account.used();
            let add = module.handler("Add").unwrap();
            let bump = module.handler("Bump").unwrap();
            for value in 0..256i64 {
                let deadline = Instant::now() + Duration::from_secs(5);
                while handle.send(pid, &add, &[value], 4096).is_err() {
                    assert!(Instant::now() < deadline, "send never drained");
                    std::thread::yield_now();
                }
            }
            let mut request = {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    match handle.request(pid, &bump, &[0], 32, Duration::from_secs(5)) {
                        Ok(request) => break request,
                        Err(_) => {
                            assert!(Instant::now() < deadline, "request never admitted");
                            std::thread::yield_now();
                        }
                    }
                }
            };
            assert_eq!(
                request.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Reply(32640))
            );
            // After the burst drains and the worker releases ownership, every
            // extra chunk and the cached spare chunk are freed and refunded,
            // bringing usage back to the spawn baseline (plus any live growth
            // chunk if still mid-transition).
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = handle.shared.lock();
                let actor = state.actor(handle.shared.identity, pid).unwrap();
                let growth = actor.mailbox.inner.growth_charged_bytes();
                let used = account.used();
                if used.bytes == baseline.bytes + growth
                    && used.processes == baseline.processes
                    && used.messages == baseline.messages
                    && used.requests == baseline.requests
                {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "usage never settled (used {:?}, baseline {:?}, growth {growth})",
                    account.used(),
                    baseline
                );
                std::thread::yield_now();
            }
            drop(request);
            drop((handle, scheduler));
            assert_eq!(root.used().messages, 0);
            drop((account, module, tenant));
            assert_eq!(root.used(), Resources::default(), "round {round}");
        }
    }
}

#[test]
fn envelope_creation_stops_at_the_process_message_quota() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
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
    let module = module();
    // The mailbox has no capacity of its own: the process message quota is the
    // bound, and it applies when the envelope is built, before any push.
    const QUOTA: u64 = 8;
    let pid = handle
        .spawn(
            &module,
            Resources {
                messages: QUOTA,
                ..limits
            },
        )
        .unwrap();
    let handler = module.handler("Drop").unwrap();

    {
        let mut state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        let build = || {
            envelope(
                actor,
                &handler,
                &[],
                100,
                ListPayload::default(),
                BytePayload::default(),
                Reply::NONE,
            )
        };
        let mut envelopes = Vec::new();
        for _ in 0..QUOTA {
            envelopes.push(build().unwrap());
        }
        assert!(matches!(
            build().err(),
            Some(RuntimeError::ResourceExhausted(detail))
                if detail.level == ResourceLevel::Process
        ));
        for message in envelopes {
            assert!(actor.mailbox.push(message).is_ok());
        }
        assert_eq!(actor.mailbox.queued(), QUOTA as usize);
        // Popping and refunding one message makes room for exactly one more.
        drop(actor.mailbox.pop());
        let refill = build().unwrap();
        assert!(build().is_err());
        actor.mailbox.push(refill).unwrap();
        drop(actor.mailbox.pop());
        while actor.mailbox.queued() > 0 {
            drop(actor.mailbox.pop());
        }

        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
        drop(retired);
    }

    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}
