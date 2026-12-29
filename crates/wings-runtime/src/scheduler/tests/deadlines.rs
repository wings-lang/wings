use super::*;

#[test]
fn running_workers_keep_delivered_timeout_ticket_while_target_cannot_start() {
    for workers in [1, 2] {
        for cancel in [false, true] {
            for stop_target in [false, true] {
                let limits = Resources {
                    bytes: 32 << 20,
                    processes: 4,
                    messages: 8,
                    requests: 4,
                };
                let root = ResourceAccount::runtime(limits);
                let tenant = root.tenant_accounted(limits).unwrap();
                let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
                let scheduler = Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        workers,
                        capacity: 2,
                        requests: 1,
                        ..SchedulerConfig::default()
                    },
                )
                .unwrap();
                let handle = scheduler.handle();
                let module = module();
                let process_limit = Resources {
                    bytes: 8 << 20,
                    ..limits
                };
                let owner = handle.spawn(&module, process_limit).unwrap();
                let target = handle.spawn(&module, process_limit).unwrap();
                let (account, target_capability) = {
                    let state = handle.shared.lock();
                    let actor = state.actor(handle.shared.identity, target).unwrap();
                    (actor.account().clone(), actor.capability())
                };
                let guard = account
                    .reserve(Resources {
                        bytes: account.limit().bytes
                            - account.used().bytes
                            - std::mem::size_of::<Envelope>() as u64,
                        ..Resources::default()
                    })
                    .unwrap();
                let effect = || crate::execution::ProcessEffect {
                    operation: wings_abi::DecodedEffectOp::plain(wings_abi::EffectOp::Request),
                    target: target_capability,
                    handler: 3,
                    arguments: MessageArguments::default(),
                    context: None,
                    callback: 0,
                    timeout_ms: if cancel { 60000 } else { 0 },
                    lists: ListPayload::default(),
                    bytes: BytePayload::default(),
                    record: None,
                };
                let (status, capability) = handle.shared.effect(owner, effect(), 32, &pool);
                assert_eq!(status, wings_abi::STATUS_OK);
                if cancel {
                    handle.shared.lock().cancel(owner, capability).unwrap();
                    handle.shared.run_queues.changed.notify_all();
                }
                let (req_slot, _) =
                    wings_abi::decode_request_capability(handle.shared.identity, capability)
                        .unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let mut state = handle.shared.lock();
                    if state
                        .requests
                        .test_with_slot(req_slot, |slot| slot.pending.is_none())
                    {
                        assert!(state.cancel(owner, capability).is_ok());
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "early completion was not delivered and retired"
                    );
                    drop(state);
                    std::thread::yield_now();
                }
                assert_eq!(root.used().requests, 0);
                handle.stop(owner).unwrap();
                assert_eq!(root.used().requests, 0);
                if stop_target {
                    handle.stop(target).unwrap();
                }
                drop(guard);
                let deadline = Instant::now() + Duration::from_secs(3);
                while root.used().requests != 0 {
                    assert!(
                        Instant::now() < deadline,
                        "target publisher was not retired"
                    );
                    std::thread::yield_now();
                }
                drop((scheduler, handle, pool, account, tenant));
                assert_eq!(root.used(), Resources::default());
            }
        }
    }
}

#[test]
fn requester_exit_and_completion_delivery_retain_target_ticket_until_publication_ends() {
    for workers in [1, 2] {
        for deliver in [false, true] {
            for self_request in [false, true] {
                let limits = Resources {
                    bytes: 32 << 20,
                    processes: 4,
                    messages: 8,
                    requests: 4,
                };
                let root = ResourceAccount::runtime(limits);
                let tenant = root.tenant_accounted(limits).unwrap();
                let scheduler = Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        workers,
                        capacity: 2,
                        requests: 1,
                        ..SchedulerConfig::default()
                    },
                )
                .unwrap();
                let handle = scheduler.handle();
                let module = module();
                let owner = handle.spawn(&module, limits).unwrap();
                let target = if self_request {
                    owner
                } else {
                    handle.spawn(&module, limits).unwrap()
                };
                let mut state = handle.shared.lock();
                let account = state
                    .actor(handle.shared.identity, owner)
                    .unwrap()
                    .account()
                    .clone();
                let request_charge = account
                    .reserve(Resources {
                        requests: 1,
                        ..Resources::default()
                    })
                    .unwrap();
                let completion_charge = account
                    .reserve(Resources {
                        messages: 1,
                        bytes: std::mem::size_of::<Envelope>() as u64,
                        ..Resources::default()
                    })
                    .unwrap();
                let key = RequestKey {
                    slot: 0,
                    generation: 1,
                };
                state.requests.test_with_slot_mut(0, |slot| {
                    slot.pending = Some(Pending {
                        owner,
                        target,
                        capability: 19,
                        deadline: Instant::now(),
                        outcome: None,
                        publisher: true,
                        delivering: false,
                        owner_retired: false,
                        completion: test_completion(
                            account.clone(),
                            module.handler("Done").unwrap(),
                            completion_charge,
                        ),
                        created_ns: 0,
                        _charge: request_charge,
                    });
                });
                if deliver {
                    state.maintain(handle.shared.identity);
                    assert_eq!(account.used().requests, 0);
                    assert!(
                        state
                            .requests
                            .test_with_slot(0, |slot| slot.pending.is_none())
                    );
                    assert!(state.cancel(owner, 19).is_err());
                    let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
                    let message = actor.mailbox.pop();
                    assert_eq!(&message.arguments()[..3], &[19, 1, 0]);
                    drop(message);
                }
                drop(state);
                handle.stop(owner).unwrap();
                if !self_request {
                    handle.stop(target).unwrap();
                }
                wait_for_actor_retirement(&handle, owner);
                if !self_request {
                    wait_for_actor_retirement(&handle, target);
                }
                let mut state = handle.shared.lock();
                assert_eq!(account.used().messages, 0);
                assert!(state.actor(handle.shared.identity, owner).is_err());
                assert_eq!(account.used().requests, 0);
                assert!(
                    state
                        .requests
                        .test_with_slot(0, |slot| slot.pending.is_none())
                );
                assert_eq!(state.requests.test_with_slot(0, |slot| slot.generation), 2);
                state.finish(key, RequestOutcome::Reply(99));
                assert_eq!(account.used().requests, 0);
                drop((state, account));
                drop((scheduler, handle, tenant));
                assert_eq!(root.used(), Resources::default());
            }
        }
    }
}

#[test]
fn completion_delivery_never_waits_for_mailbox_space_and_late_reply_cannot_reuse_exhausted_generation()
 {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 4,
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
    let mut state = handle.shared.lock();
    let actor = state.actor(handle.shared.identity, pid).unwrap();
    let charge = actor
        .account()
        .reserve(Resources {
            requests: 1,
            ..Resources::default()
        })
        .unwrap();
    let completion = actor
        .account()
        .reserve(Resources {
            messages: 1,
            bytes: std::mem::size_of::<Envelope>() as u64,
            ..Resources::default()
        })
        .unwrap();
    let message = envelope(
        actor,
        &module.handler("Drop").unwrap(),
        &[],
        32,
        ListPayload::default(),
        BytePayload::default(),
        Reply::NONE,
    )
    .unwrap();
    state
        .actor_mut(handle.shared.identity, pid)
        .unwrap()
        .mailbox
        .push(message)
        .unwrap();
    let owner_account = state
        .actor(handle.shared.identity, pid)
        .unwrap()
        .account()
        .clone();
    let key = RequestKey {
        slot: 0,
        generation: u64::MAX,
    };
    state.requests.test_with_slot_mut(0, |slot| {
        slot.generation = u64::MAX;
        slot.pending = Some(Pending {
            owner: pid,
            target: pid,
            capability: 17,
            deadline: Instant::now() + Duration::from_secs(10),
            outcome: Some(RequestOutcome::Cancelled),
            publisher: true,
            delivering: false,
            owner_retired: false,
            completion: test_completion(owner_account, module.handler("Done").unwrap(), completion),
            created_ns: 0,
            _charge: charge,
        });
    });
    // The completion's message charge was reserved when the request was made,
    // so delivery never waits for mailbox space: it queues behind the message
    // already waiting.
    state.maintain(handle.shared.identity);
    assert!(
        state
            .requests
            .test_with_slot(0, |slot| slot.pending.is_none())
    );
    assert_eq!(state.requests.test_with_slot(0, |slot| slot.generation), 0);
    assert_eq!(
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .used()
            .requests,
        0
    );
    assert!(state.cancel(pid, 17).is_err());
    let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
    drop(actor.mailbox.pop());
    let completion = actor.mailbox.pop();
    assert_eq!(completion.arguments(), &[17, 2, 0]);
    drop(completion);
    assert_eq!(actor.account().used().messages, 0);
    state.finish(key, RequestOutcome::Reply(99));
    assert!(
        state
            .requests
            .test_with_slot(0, |slot| slot.pending.is_none())
    );
    assert_eq!(state.requests.test_with_slot(0, |slot| slot.generation), 0);
    state.finish(key, RequestOutcome::Reply(100));
    assert_eq!(
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .used()
            .requests,
        0
    );
    state.slots[pid.slot as usize].generation = u32::MAX;
    let last = state.pid(handle.shared.identity, pid.slot as usize);
    let retired = state.retire(handle.shared.identity, last).unwrap();
    assert_eq!(state.slots[pid.slot as usize].generation, 0);
    drop((state, retired));
    assert!(handle.spawn(&module, limits).is_err());
    drop((scheduler, handle, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn mid_delivery_owner_retire_balances_completions_pending_across_all_paths() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 64,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();

    // Case 1 & 2: owner retires while ReadyDelivery is in-flight, followed by
    // either finish_fast_delivery (true) or defer_fast_delivery (false).
    for finish_delivery in [true, false] {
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
        let owner = handle.spawn(&module, limits).unwrap();
        let target = handle.spawn(&module, limits).unwrap();

        let (item, owner_account) = {
            let state = handle.shared.lock();
            let account = state
                .actor(handle.shared.identity, owner)
                .unwrap()
                .account()
                .clone();
            let request_charge = account
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap();
            let completion_charge = account
                .reserve(Resources {
                    messages: 1,
                    bytes: std::mem::size_of::<Envelope>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            let slot_gen = state.requests.test_with_slot(0, |s| s.generation);
            state.requests.test_with_slot_mut(0, |slot| {
                slot.pending = Some(Pending {
                    owner,
                    target,
                    capability: 41,
                    deadline: Instant::now() + Duration::from_secs(60),
                    outcome: None,
                    publisher: true,
                    delivering: false,
                    owner_retired: false,
                    completion: test_completion(
                        account.clone(),
                        module.handler("Done").unwrap(),
                        completion_charge,
                    ),
                    created_ns: 0,
                    _charge: request_charge,
                });
            });
            assert_eq!(state.requests.test_completions_pending(), 1);
            let key = RequestKey {
                slot: 0,
                generation: slot_gen,
            };
            let item = state
                .requests
                .take_for_fast_delivery(key, RequestOutcome::Reply(123))
                .0
                .expect("in-flight fast delivery");
            assert_eq!(state.requests.test_completions_pending(), 1);
            (item, account)
        };

        {
            let mut state = handle.shared.lock();
            let retired_owner = state.retire(handle.shared.identity, owner).unwrap();
            let retired_target = state.retire(handle.shared.identity, target).unwrap();
            drop((retired_owner, retired_target));
            // Completion is still held by `item`, so count stays 1 until item resolves.
            assert_eq!(state.requests.test_completions_pending(), 1);
        }

        if finish_delivery {
            let super::super::requests::ReadyDelivery {
                global_index,
                generation,
                completion,
                ..
            } = item;
            drop(completion);
            handle
                .shared
                .requests
                .finish_fast_delivery(global_index, generation);
        } else {
            let res = handle.shared.requests.defer_fast_delivery(
                item.global_index,
                item.generation,
                item.completion,
            );
            assert!(res.is_err());
        }

        assert_eq!(handle.shared.requests.test_completions_pending(), 0);
        assert_eq!(handle.shared.requests.test_ready_total(), 0);
        assert!(!handle.shared.requests.has_maintain_work(Instant::now()));
        assert!(handle.shared.requests.test_all_empty());
        assert_eq!(owner_account.used().messages, 0);
        assert_eq!(owner_account.used().requests, 0);
        drop((owner_account, handle, scheduler));
    }

    // Case 3: deliver_ready_completion against a stopping owner abandons immediately
    // without leaking completions_pending or underflowing on subsequent retire.
    {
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
        let owner = handle.spawn(&module, limits).unwrap();
        let target = handle.spawn(&module, limits).unwrap();

        let item = {
            let mut state = handle.shared.lock();
            let account = state
                .actor(handle.shared.identity, owner)
                .unwrap()
                .account()
                .clone();
            let request_charge = account
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap();
            let completion_charge = account
                .reserve(Resources {
                    messages: 1,
                    bytes: std::mem::size_of::<Envelope>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            let slot_gen = state.requests.test_with_slot(0, |s| s.generation);
            state.requests.test_with_slot_mut(0, |slot| {
                slot.pending = Some(Pending {
                    owner,
                    target,
                    capability: 55,
                    deadline: Instant::now() + Duration::from_secs(60),
                    outcome: None,
                    publisher: true,
                    delivering: false,
                    owner_retired: false,
                    completion: test_completion(
                        account,
                        module.handler("Done").unwrap(),
                        completion_charge,
                    ),
                    created_ns: 0,
                    _charge: request_charge,
                });
            });
            let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
            actor.mailbox.mark_stopping();
            state
                .requests
                .take_for_fast_delivery(
                    RequestKey {
                        slot: 0,
                        generation: slot_gen,
                    },
                    RequestOutcome::Reply(9),
                )
                .0
                .expect("ready delivery")
        };

        handle.shared.deliver_ready_completion(None, item);
        assert_eq!(handle.shared.requests.test_completions_pending(), 0);
        assert_eq!(handle.shared.requests.test_ready_total(), 0);
        assert!(!handle.shared.requests.has_maintain_work(Instant::now()));
        assert!(handle.shared.requests.test_all_empty());

        {
            let mut state = handle.shared.lock();
            let r1 = state.retire(handle.shared.identity, owner).unwrap();
            let r2 = state.retire(handle.shared.identity, target).unwrap();
            drop((r1, r2));
        }
        assert_eq!(handle.shared.requests.test_completions_pending(), 0);
        drop((handle, scheduler));
    }

    drop(tenant);
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn stale_ready_delivery_generation_does_not_clobber_reused_slot_and_stopping_owner_clears_ready_bits()
 {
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
    let owner = handle.spawn(&module, limits).unwrap();
    let target = handle.spawn(&module, limits).unwrap();

    // Part 1: stale generation passed to defer_fast_delivery / finish_fast_delivery
    // does not mutate a live slot at a different generation, while still balancing
    // completions_pending for the consumed/dropped in-flight Completion.
    let stale_item = {
        let state = handle.shared.lock();
        let account = state
            .actor(handle.shared.identity, owner)
            .unwrap()
            .account()
            .clone();
        for idx in [0usize, 1usize] {
            let req_charge = account
                .reserve(Resources {
                    requests: 1,
                    ..Resources::default()
                })
                .unwrap();
            let comp_charge = account
                .reserve(Resources {
                    messages: 1,
                    bytes: std::mem::size_of::<Envelope>() as u64,
                    ..Resources::default()
                })
                .unwrap();
            state.requests.test_with_slot_mut(idx, |slot| {
                slot.pending = Some(Pending {
                    owner,
                    target,
                    capability: 70 + idx as i64,
                    deadline: Instant::now() + Duration::from_secs(60),
                    outcome: Some(RequestOutcome::Reply(7)),
                    publisher: false,
                    delivering: false,
                    owner_retired: false,
                    completion: test_completion(
                        account.clone(),
                        module.handler("Done").unwrap(),
                        comp_charge,
                    ),
                    created_ns: 0,
                    _charge: req_charge,
                });
            });
        }
        assert_eq!(state.requests.test_completions_pending(), 2);
        let gen0 = state.requests.test_with_slot(0, |s| s.generation);
        state
            .requests
            .take_for_fast_delivery(
                RequestKey {
                    slot: 0,
                    generation: gen0,
                },
                RequestOutcome::Reply(7),
            )
            .0
            .expect("slot 0 delivery")
    };

    // Pass slot 1's index with a mismatched generation (999): slot 1 must stay untouched!
    let defer_res = handle
        .shared
        .requests
        .defer_fast_delivery(1, 999, stale_item.completion);
    assert!(defer_res.is_err());
    drop(defer_res);
    assert_eq!(handle.shared.requests.test_completions_pending(), 1);
    assert!(handle.shared.requests.test_with_slot(1, |slot| {
        slot.generation == 1
            && slot
                .pending
                .as_ref()
                .is_some_and(|p| p.completion.is_some() && !p.delivering)
    }));
    // Clean up slot 0's delivering flag at its real generation without double-decrementing:
    handle.shared.requests.test_with_slot_mut(0, |slot| {
        if let Some(p) = &mut slot.pending {
            p.delivering = false;
        }
        super::super::requests::retire_request(slot);
    });

    // Part 2: slot 1 has a ready completion targeting `owner`, and `owner` enters `stopping`.
    // `maintain` must immediately retire slot 1, dropping ready_total and completions_pending to 0.
    assert_eq!(handle.shared.requests.test_ready_total(), 1);
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
        actor.mailbox.mark_stopping();
        state.maintain(handle.shared.identity);
        assert_eq!(state.requests.test_ready_total(), 0);
        assert_eq!(state.requests.test_completions_pending(), 0);
        assert!(!state.requests.has_maintain_work(Instant::now()));
        assert!(
            state
                .requests
                .test_with_slot(1, |s| s.pending.is_none() && s.generation == 2)
        );

        let r1 = state.retire(handle.shared.identity, owner).unwrap();
        let r2 = state.retire(handle.shared.identity, target).unwrap();
        drop((r1, r2));
    }

    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}
