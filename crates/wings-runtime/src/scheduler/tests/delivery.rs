use super::*;

#[test]
fn reference_completion_is_delivered_without_waiting_or_discarded_with_its_owner() {
    for reply_type in [
        ValueType::ListRef(0),
        ValueType::BytesRef,
        ValueType::StringRef,
    ] {
        for workers in [1, 2] {
            for owner_exits in [false, true] {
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
                        requests: 2,
                        ..SchedulerConfig::default()
                    },
                )
                .unwrap();
                let handle = scheduler.handle();
                let mut module = module();
                let data = Arc::get_mut(&mut module.inner).unwrap();
                data.manifest.handlers[0].parameters[2].1 = reply_type;
                data.manifest.handlers[0].completion = Some(reply_type);
                data.entries[0] = if reply_type == ValueType::ListRef(0) {
                    crate::tests::list_completion
                } else if reply_type == ValueType::StringRef {
                    crate::tests::string_completion
                } else {
                    crate::tests::bytes_completion
                };
                data.manifest.validate().unwrap();
                let owner = handle.spawn_with_heap(&module, limits, 4).unwrap();
                let target = handle.spawn_with_heap(&module, limits, 4).unwrap();
                let mut state = handle.shared.lock();
                let actor = state.actor_mut(handle.shared.identity, owner).unwrap();
                let account = actor.account().clone();
                let message = envelope(
                    actor,
                    &module.handler("Drop").unwrap(),
                    &[],
                    128,
                    ListPayload::default(),
                    BytePayload::default(),
                    false,
                    Reply::NONE,
                )
                .unwrap();
                actor.mailbox.push(message).unwrap();
                let target_account = state
                    .actor(handle.shared.identity, target)
                    .unwrap()
                    .account()
                    .clone();
                let target_baseline = target_account.used();
                let retained = if reply_type == ValueType::ListRef(0) {
                    RequestOutcome::ReplyList(
                        crate::IntListReply::copy(&target_account, &[i64::MIN, i64::MAX]).unwrap(),
                    )
                } else if reply_type == ValueType::StringRef {
                    RequestOutcome::ReplyString(crate::tests::copied_string_reply(
                        &target_account,
                        "中😀",
                    ))
                } else {
                    let mut payload = BytePayload::new(&target_account, 1, 2).unwrap();
                    payload.data.extend_from_slice(&[0, 255]);
                    RequestOutcome::ReplyBytes(
                        crate::BytesReply::from_payload(&target_account, payload).unwrap(),
                    )
                };
                state.requests.test_with_slot_mut(0, |slot| {
                    slot.pending = Some(Pending {
                        owner,
                        target,
                        capability: 17,
                        deadline: Instant::now() + Duration::from_secs(60),
                        outcome: Some(retained.clone()),
                        publisher: false,
                        delivering: false,
                        owner_retired: false,
                        completion: Some(Completion {
                            io_cancel: None,
                            owner_account: account.clone(),
                            handler: module.handler("Done").unwrap(),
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
                // The completion's charge was reserved with the request, so it is
                // delivered at once, queued behind the message already waiting.
                state.maintain(handle.shared.identity);
                assert!(
                    state
                        .requests
                        .test_with_slot(0, |slot| slot.pending.is_none())
                );
                if owner_exits {
                    drop(state.retire(handle.shared.identity, owner));
                } else {
                    drop(
                        state
                            .actor_mut(handle.shared.identity, owner)
                            .unwrap()
                            .mailbox
                            .pop(),
                    );
                    let message = state
                        .actor_mut(handle.shared.identity, owner)
                        .unwrap()
                        .mailbox
                        .pop();
                    assert_eq!(
                        message.arguments()[..3],
                        [
                            17,
                            0,
                            ListPayload::encode(
                                0,
                                if reply_type == ValueType::StringRef {
                                    7
                                } else {
                                    2
                                }
                            )
                        ]
                    );
                    let lists = message.lists();
                    let bytes = message.bytes();
                    if reply_type == ValueType::ListRef(0) {
                        assert!(lists.valid(&message.arguments()[..3], 4));
                        assert_eq!(lists.values[..2], [i64::MIN, i64::MAX]);
                    } else if reply_type == ValueType::StringRef {
                        assert!(bytes.valid(&message.arguments()[..3], 4));
                        assert_eq!(bytes.string_mask, 4);
                        assert_eq!(bytes.as_slice(), "中😀".as_bytes());
                    } else {
                        assert!(bytes.valid(&message.arguments()[..3], 4));
                        assert_eq!(bytes.as_slice(), [0, 255]);
                        assert!(bytes.data.is_empty());
                    }
                    state.remove_ready(owner.slot as usize);
                }
                assert!(
                    state
                        .requests
                        .test_with_slot(0, |slot| slot.pending.is_none())
                );
                assert!(target_account.used().bytes > target_baseline.bytes);
                drop(retained);
                assert_eq!(target_account.used(), target_baseline);
                drop(state);
                drop((scheduler, handle, target_account, account, tenant));
                assert_eq!(root.used(), Resources::default());
            }
        }
    }
}

#[test]
fn copy_request_protocol_checks_callback_before_publication_and_preserves_failed_state() {
    for workers in [1, 2] {
        for reply in [
            ValueType::Int,
            ValueType::Bool,
            ValueType::Unit,
            ValueType::Pid,
            ValueType::ListRef(0),
            ValueType::BytesRef,
            ValueType::StringRef,
        ] {
            for callback in [
                ValueType::Int,
                ValueType::Bool,
                ValueType::Unit,
                ValueType::Pid,
                ValueType::ListRef(0),
                ValueType::BytesRef,
                ValueType::StringRef,
            ] {
                for corrupt in [false, true] {
                    if corrupt
                        && (matches!(reply, ValueType::Int | ValueType::Pid) || callback != reply)
                    {
                        continue;
                    }
                    let limits = Resources {
                        bytes: 32 << 20,
                        processes: 2,
                        messages: 4,
                        requests: 2,
                    };
                    let root = ResourceAccount::runtime(limits);
                    let tenant = root.tenant_accounted(limits).unwrap();
                    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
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
                    let mut module = module();
                    let data = Arc::get_mut(&mut module.inner).unwrap();
                    data.manifest.handlers[0].parameters[2].1 = callback;
                    data.manifest.handlers[0].completion = Some(callback);
                    data.manifest.handlers[3].reply = Some(reply);
                    data.entries[0] = if callback == ValueType::ListRef(0) {
                        crate::tests::list_completion
                    } else if callback == ValueType::StringRef {
                        crate::tests::string_completion
                    } else if callback == ValueType::BytesRef {
                        crate::tests::bytes_completion
                    } else {
                        scalar_completion
                    };
                    if corrupt {
                        data.entries[3] = invalid_scalar_reply;
                    } else if reply == ValueType::ListRef(0) {
                        data.entries[3] = crate::tests::list_reply;
                    } else if reply == ValueType::StringRef {
                        data.entries[3] = crate::tests::string_reply;
                    } else if reply == ValueType::BytesRef {
                        data.entries[3] = crate::tests::bytes_reply;
                    }
                    data.manifest.validate().unwrap();
                    let owner = handle.spawn_with_heap(&module, limits, 4).unwrap();
                    let target = handle.spawn_with_heap(&module, limits, 4).unwrap();
                    let target_capability = handle
                        .shared
                        .lock()
                        .actor(handle.shared.identity, target)
                        .unwrap()
                        .capability();
                    let baseline = root.used();
                    let effect = crate::execution::ProcessEffect {
                        operation: wings_abi::DecodedEffectOp::plain(wings_abi::EffectOp::Request),
                        target: target_capability,
                        handler: 3,
                        arguments: MessageArguments::default(),
                        context: None,
                        callback: 0,
                        timeout_ms: 60000,
                        lists: ListPayload::default(),
                        bytes: BytePayload::default(),
                    };
                    let result = handle.shared.effect(owner, effect, 128, &pool);
                    if callback != reply {
                        assert_eq!(result, (wings_abi::STATUS_REQUEST_REJECTED, 0));
                        assert_eq!(root.used(), baseline);
                        assert_eq!(handle.snapshot(owner).unwrap().queued, 0);
                        assert_eq!(handle.snapshot(target).unwrap().queued, 0);
                    } else {
                        assert_eq!(result.0, wings_abi::STATUS_OK);
                        assert!(result.1 > 0);
                        let end = Instant::now() + Duration::from_secs(3);
                        loop {
                            let state = handle.shared.lock();
                            let actor = state.actor(handle.shared.identity, owner).unwrap();
                            let exec = actor.mailbox.exec_lock();
                            if state.requests.test_all_empty()
                                && exec.owner().is_none()
                                && actor.mailbox.queued() == 0
                            {
                                assert_eq!(
                                    exec.committed_state(),
                                    Some(if corrupt { 300 } else { 0 })
                                );
                                break;
                            }
                            drop(exec);
                            assert!(Instant::now() < end, "scalar completion deadline");
                            drop(state);
                            std::thread::yield_now();
                        }
                        if corrupt {
                            let exit = handle.last_exit().unwrap();
                            assert_eq!(exit.pid, target);
                            assert_eq!(exit.committed_state, Some(0));
                            assert_eq!(
                                exit.reason,
                                SchedulerExitReason::Managed(
                                    if matches!(
                                        reply,
                                        ValueType::ListRef(_)
                                            | ValueType::BytesRef
                                            | ValueType::StringRef
                                    ) {
                                        ExecutionFault::InvalidRoot
                                    } else {
                                        ExecutionFault::InvalidOutput
                                    }
                                )
                            );
                        }
                    }
                    drop((scheduler, handle, pool, tenant));
                    assert_eq!(root.used(), Resources::default());
                }
            }
        }
    }
}

#[test]
fn typed_host_preparation_cannot_publish_to_stopped_reused_or_closed_targets() {
    for workers in [1, 2] {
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
                workers,
                capacity: 1,
                requests: 1,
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
        let pid = handle
            .spawn_with_heap(
                &module,
                Resources {
                    bytes: 8 << 20,
                    // One queued blocker fills the quota.
                    messages: 1,
                    ..limits
                },
                4,
            )
            .unwrap();
        let baseline = root.used();
        assert!(
            handle
                .send_values(pid, &store, &[MessageValue::Int(0)], 32)
                .is_err()
        );
        assert!(
            handle
                .request_values(
                    pid,
                    &store,
                    &[MessageValue::Bytes(&[1; 8])],
                    32,
                    Duration::from_secs(60)
                )
                .is_err()
        );
        assert_eq!(root.used(), baseline);
        let account = handle
            .shared
            .lock()
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .clone();
        let (request, publisher) = handle
            .shared
            .replies
            .start(
                Instant::now() + Duration::from_secs(60),
                &account,
                ValueType::Int,
            )
            .unwrap();
        let full = root.used();
        assert_eq!(
            handle
                .request_values(
                    pid,
                    &module.handler("Read").unwrap(),
                    &[MessageValue::Bytes(&[17; 8])],
                    32,
                    Duration::from_secs(60)
                )
                .err()
                .unwrap(),
            RuntimeError::RequestTableFull
        );
        assert_eq!(root.used(), full);
        drop((request, publisher));
        assert_eq!(root.used(), baseline);
        let fill = account
            .reserve(Resources {
                bytes: account.limit().bytes - account.used().bytes - 8,
                ..Resources::default()
            })
            .unwrap();
        let filled = root.used();
        assert!(
            handle
                .send_values(pid, &store, &[MessageValue::Bytes(&[17; 8])], 32)
                .is_err()
        );
        assert_eq!(root.used(), filled);
        drop((fill, account));
        // Preparing a host message copies its payload; the message quota is
        // taken when it is published.
        let prepared = handle
            .host_message(pid, &store, &[MessageValue::Bytes(&[17; 8])], false)
            .unwrap();
        {
            let mut state = handle.shared.lock();
            let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
            let blocker = envelope(
                actor,
                &module.handler("Drop").unwrap(),
                &[],
                32,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(blocker).unwrap();
        }
        let blocked = root.used();
        assert!(
            handle
                .publish_values(pid, &store, prepared, 32, None)
                .err()
                .unwrap()
                .is_resource_exhausted_at(ResourceLevel::Process)
        );
        assert_eq!(root.used().bytes + 8, blocked.bytes);
        {
            let mut state = handle.shared.lock();
            let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
            drop(actor.mailbox.pop());
        }
        assert_eq!(root.used(), baseline);
        let mut source = [17; 4096];
        let prepared = handle
            .host_message(pid, &store, &[MessageValue::Bytes(&source)], false)
            .unwrap();
        let account = handle
            .shared
            .lock()
            .actor(handle.shared.identity, pid)
            .unwrap()
            .account()
            .clone();
        source.fill(99);
        assert_eq!(prepared.bytes.data, [17; 4096]);
        handle.stop(pid).unwrap();
        assert_eq!(
            account.used(),
            Resources {
                bytes: 4096,
                ..Resources::default()
            }
        );
        let replacement = handle.spawn_with_heap(&module, limits, 4).unwrap();
        assert_ne!(replacement, pid);
        let before = root.used();
        assert!(
            handle
                .publish_values(pid, &store, prepared, 32, None)
                .is_err()
        );
        assert_eq!(root.used().bytes + 4096, before.bytes);
        assert_eq!(account.used(), Resources::default());
        assert_eq!(handle.snapshot(replacement).unwrap().queued, 0);
        let prepared = handle
            .host_message(replacement, &store, &[MessageValue::Bytes(&source)], false)
            .unwrap();
        drop(scheduler);
        assert!(
            handle
                .publish_values(replacement, &store, prepared, 32, None)
                .is_err()
        );
        drop((account, handle, tenant));
        assert_eq!(root.used(), Resources::default());
    }
}
