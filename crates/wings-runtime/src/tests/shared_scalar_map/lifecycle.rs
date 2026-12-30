use super::*;

#[test]
fn shared_scalar_map_verification_gate_rejects_unverified_bool_and_non_scalar_types() {
    // 1. Unit-level validation gate on `TypedValue::SharedScalarMap`.
    let quota = Resources {
        bytes: 16 << 20,
        processes: 4,
        messages: 16,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(quota);
    let tenant = runtime.tenant(quota).unwrap();
    let proc = tenant.process(quota).unwrap();
    let mut heap = RecordHeap::new(&proc, 64, 8).unwrap();
    let mut map_ref = {
        let mut pending = Some(crate::heap::PreparedMap::empty(0));
        let mut cursor = 0;
        loop {
            if let Some(r) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
                break r;
            }
        }
    };
    for k in 0..16u64 {
        let base = heap.map(map_ref).unwrap();
        let prep = crate::heap::PreparedMap::from_insert(
            base,
            MapEntry {
                hash: hash_scalar_key(k),
                key: k,
                value: k & 1,
            },
            &proc,
            &mut |a, b| Ok(a == b),
        )
        .unwrap();
        let mut cursor = 0;
        let mut pending = Some(prep);
        loop {
            if let Some(r) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
                map_ref = r;
                break;
            }
        }
    }
    let root = heap.map(map_ref).unwrap().root_clone();
    let int_shared = TypedValue::SharedScalarMap(SharedScalarMap {
        root: root.clone(),
        len: 16,
        kind: ScalarMapKind::IntInt,
    });
    let bool_shared = TypedValue::SharedScalarMap(SharedScalarMap {
        root,
        len: 16,
        kind: ScalarMapKind::IntBool,
    });
    let budget = MessageTransferBudget::default();

    let map_schemas = [
        MapSchema {
            key: ValueType::Int,
            value: ValueType::Int,
        },
        MapSchema {
            key: ValueType::Int,
            value: ValueType::Bool,
        },
        MapSchema {
            key: ValueType::Int,
            value: ValueType::Float,
        },
        MapSchema {
            key: ValueType::Int,
            value: ValueType::RequestId,
        },
        MapSchema {
            key: ValueType::Int,
            value: ValueType::Pid,
        },
        MapSchema {
            key: ValueType::StringRef,
            value: ValueType::Int,
        },
    ];
    let schemas = SchemaSet::new(&[], &[], &map_schemas);

    let check = |val: &TypedValue, idx: u16| {
        let mut nodes = 0;
        let mut bytes = 0;
        val.validate_against_budget_chunked(
            ValueType::MapRef(idx),
            schemas,
            0,
            &mut nodes,
            &mut bytes,
            budget,
            &mut || Ok(()),
        )
    };
    assert!(check(&int_shared, 0).is_ok());
    assert!(matches!(
        check(&int_shared, 1),
        Err(TypedValidateError::Invalid(_))
    ));
    assert!(matches!(
        check(&int_shared, 2),
        Err(TypedValidateError::Invalid(_))
    ));
    assert!(matches!(
        check(&int_shared, 3),
        Err(TypedValidateError::Invalid(_))
    ));
    assert!(matches!(
        check(&int_shared, 4),
        Err(TypedValidateError::Invalid(_))
    ));
    assert!(matches!(
        check(&int_shared, 5),
        Err(TypedValidateError::Invalid(_))
    ));
    assert!(check(&bool_shared, 1).is_ok());
    assert!(matches!(
        check(&bool_shared, 0),
        Err(TypedValidateError::Invalid(_))
    ));
    drop((int_shared, bool_shared, heap, proc, tenant));
    assert_eq!(runtime.used(), Resources::default());

    // 2. End-to-end gate: a dirty `map<int, bool>` containing value `2` clears
    //    `MAP_FLAG_ALL_BOOL_VALUES`, cannot enter `SharedScalarMap`, and is
    //    rejected across both `tell` and direct/deferred reply.
    let quota = Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    };
    let runtime = ResourceAccount::runtime(quota);
    let tenant = runtime.tenant_accounted(quota).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let (bool_mod, bool_child_mod) = build_map_actor_pair(ValueType::Bool);
    handle
        .register_modules(&[bool_mod.clone(), bool_child_mod.clone()])
        .unwrap();

    let build_h = bool_mod.handler("Build").unwrap();
    let send_h = bool_mod.handler("SendStateTo").unwrap();
    let ret_h = bool_mod.handler("ReturnState").unwrap();
    let len_h = bool_mod.handler("Len").unwrap();

    let dirty_sender = handle.spawn_with_heap(&bool_mod, quota, 256).unwrap();
    let receiver = handle.spawn_with_heap(&bool_mod, quota, 256).unwrap();
    // mode = 2 inserts value `2` at key `0` (invalid bool).
    assert_eq!(
        call_int(
            &handle,
            dirty_sender,
            &build_h,
            &[MessageValue::Int(16), MessageValue::Int(2)]
        ),
        16
    );
    // `try_send` must reject dirty bool map rather than sharing it.
    let try_res = call_int(
        &handle,
        dirty_sender,
        &send_h,
        &[
            MessageValue::Pid(receiver.encode_capability()),
            MessageValue::Int(1),
        ],
    );
    assert_ne!(try_res, 0, "dirty bool map must be rejected on send");
    assert_eq!(call_int(&handle, receiver, &len_h, &[]), 0);

    // Direct reply must also fail validation for dirty bool map.
    let mut bad_reply = handle
        .request(dirty_sender, &ret_h, &[], 2_000_000, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        bad_reply.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Failed)
    );
    drop(bad_reply);

    // 3. `map<int, float>` remains on standard `TypedValue::Map` (not `SharedScalarMap`)
    //    and roundtrips intact.
    let (float_mod, _) = build_map_actor_pair(ValueType::Float);
    let float_actor = handle.spawn_with_heap(&float_mod, quota, 256).unwrap();
    let f_build = float_mod.handler("Build").unwrap();
    let f_ret = float_mod.handler("ReturnState").unwrap();
    assert_eq!(
        call_int(
            &handle,
            float_actor,
            &f_build,
            &[MessageValue::Int(16), MessageValue::Int(0)]
        ),
        16
    );
    let mut f_reply = handle
        .request(float_actor, &f_ret, &[], 2_000_000, Duration::from_secs(5))
        .unwrap();
    match f_reply.wait(Duration::from_secs(5)).unwrap() {
        Some(RequestOutcome::ReplyTypedList(reply)) => {
            assert_eq!(reply.len(), 16);
            assert!(
                matches!(reply.value(), TypedValue::Map(_)),
                "map<int, float> must not enter SharedScalarMap"
            );
        }
        other => panic!("expected ReplyTypedList(Map), got {other:?}"),
    }
    drop(f_reply);

    drop((
        handle,
        scheduler,
        bool_mod,
        bool_child_mod,
        float_mod,
        tenant,
    ));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn shared_scalar_map_cow_isolation_sender_exit_rejection_and_cancel_accounting() {
    let budget = MessageTransferBudget::new(8_192, 2 << 20).unwrap();
    let quota = Resources {
        bytes: 128 << 20,
        processes: 32,
        messages: 128,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(quota);
    let tenant = runtime.tenant_accounted(quota).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 32,
            requests: 32,
            transfer_budget: budget,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let (actor_mod, child_mod) = build_map_actor_pair(ValueType::Int);
    handle
        .register_modules(&[actor_mod.clone(), child_mod.clone()])
        .unwrap();

    let build_h = actor_mod.handler("Build").unwrap();
    let send_h = actor_mod.handler("SendStateTo").unwrap();
    let mutate_h = actor_mod.handler("MutateKey").unwrap();
    let get_h = actor_mod.handler("GetKey").unwrap();
    let len_h = actor_mod.handler("Len").unwrap();
    let cancel_h = actor_mod.handler("AskThenCancel").unwrap();
    let gate_h = actor_mod.handler("WaitGate").unwrap();

    let n = 2_048i64;
    let sender = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
    let recv_a = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
    let recv_b = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();

    let sender_before_build = handle.snapshot(sender).unwrap().resources.bytes;
    assert_eq!(
        call_int(
            &handle,
            sender,
            &build_h,
            &[MessageValue::Int(n), MessageValue::Int(0)]
        ),
        n
    );
    let sender_after_build = handle.snapshot(sender).unwrap().resources.bytes;
    let map_subtree_bytes = sender_after_build.saturating_sub(sender_before_build);
    assert!(
        map_subtree_bytes >= 48 * 1024,
        "2048-entry HAMT should occupy at least 48 KiB, got {map_subtree_bytes}"
    );

    // Share the 2,048-entry map from sender to recv_a and recv_b.
    for &target in &[recv_a, recv_b] {
        assert_eq!(
            call_int(
                &handle,
                sender,
                &send_h,
                &[
                    MessageValue::Pid(target.encode_capability()),
                    MessageValue::Int(0),
                ]
            ),
            0
        );
        wait_len(&handle, target, &len_h, n);
    }

    // 1. Independent COW mutations on sender, recv_a, and recv_b (including inplace flag).
    let recv_a_before_cow = handle.snapshot(recv_a).unwrap().resources.bytes;
    assert_eq!(
        call_int(
            &handle,
            sender,
            &mutate_h,
            &[
                MessageValue::Int(0),
                MessageValue::Int(999_000),
                MessageValue::Int(1),
            ]
        ),
        n
    );
    assert_eq!(
        call_int(
            &handle,
            recv_a,
            &mutate_h,
            &[
                MessageValue::Int(0),
                MessageValue::Int(111_000),
                MessageValue::Int(1),
            ]
        ),
        n
    );
    assert_eq!(
        call_int(
            &handle,
            recv_a,
            &mutate_h,
            &[
                MessageValue::Int(100_000),
                MessageValue::Int(777),
                MessageValue::Int(0),
            ]
        ),
        n + 1
    );
    let recv_a_cow_delta = handle
        .snapshot(recv_a)
        .unwrap()
        .resources
        .bytes
        .saturating_sub(recv_a_before_cow);
    assert!(
        recv_a_cow_delta > 0 && recv_a_cow_delta < map_subtree_bytes / 4,
        "COW path update should charge only path nodes ({recv_a_cow_delta} B vs full {map_subtree_bytes} B)"
    );
    assert_eq!(
        call_int(
            &handle,
            recv_b,
            &mutate_h,
            &[
                MessageValue::Int(1),
                MessageValue::Int(222_000),
                MessageValue::Int(1),
            ]
        ),
        n
    );

    // Every actor observes only its own snapshot.
    assert_eq!(
        call_int(&handle, sender, &get_h, &[MessageValue::Int(0)]),
        999_000
    );
    assert_eq!(
        call_int(&handle, sender, &get_h, &[MessageValue::Int(1)]),
        17
    );
    assert_eq!(
        call_int(&handle, sender, &get_h, &[MessageValue::Int(100_000)]),
        -1
    );

    assert_eq!(
        call_int(&handle, recv_a, &get_h, &[MessageValue::Int(0)]),
        111_000
    );
    assert_eq!(
        call_int(&handle, recv_a, &get_h, &[MessageValue::Int(1)]),
        17
    );
    assert_eq!(
        call_int(&handle, recv_a, &get_h, &[MessageValue::Int(100_000)]),
        777
    );

    assert_eq!(
        call_int(&handle, recv_b, &get_h, &[MessageValue::Int(0)]),
        7
    );
    assert_eq!(
        call_int(&handle, recv_b, &get_h, &[MessageValue::Int(1)]),
        222_000
    );
    assert_eq!(
        call_int(&handle, recv_b, &get_h, &[MessageValue::Int(100_000)]),
        -1
    );

    // 2. Receiver rejection: tight process byte quota (< subtree_bytes) rejects immediately.
    let tight_recv = handle
        .spawn_with_heap(
            &actor_mod,
            Resources {
                bytes: 32 << 10,
                processes: 1,
                messages: 16,
                requests: 16,
            },
            16,
        )
        .unwrap();
    let tenant_before_reject = tenant.used().bytes;
    let reject_code = call_int(
        &handle,
        sender,
        &send_h,
        &[
            MessageValue::Pid(tight_recv.encode_capability()),
            MessageValue::Int(1),
        ],
    );
    assert_eq!(reject_code, SUBMIT_REJECT_TARGET_FULL);
    assert_eq!(
        call_int(&handle, sender, &get_h, &[MessageValue::Int(0)]),
        999_000
    );
    assert!(
        tenant.used().bytes <= tenant_before_reject + 4096,
        "rejected shared-map send must not leak tenant bytes"
    );

    // 3. Receiver rejection: full mailbox (messages = 1) while receiver is busy in WaitGate.
    let full_recv = handle
        .spawn_with_heap(
            &actor_mod,
            Resources {
                bytes: 8 << 20,
                processes: 1,
                messages: 1,
                requests: 8,
            },
            64,
        )
        .unwrap();
    BLOCK_GATE.store(true, Ordering::Release);
    let mut gate_req = handle
        .request(full_recv, &gate_h, &[], 50_000_000, Duration::from_secs(5))
        .unwrap();
    // Queue 1 message to fill full_recv's 1-slot mailbox while WaitGate is running.
    std::thread::sleep(Duration::from_millis(10));
    let _ = call_int(
        &handle,
        sender,
        &send_h,
        &[
            MessageValue::Pid(full_recv.encode_capability()),
            MessageValue::Int(1),
        ],
    );
    let second_try = call_int(
        &handle,
        sender,
        &send_h,
        &[
            MessageValue::Pid(full_recv.encode_capability()),
            MessageValue::Int(1),
        ],
    );
    assert_eq!(second_try, SUBMIT_REJECT_TARGET_FULL);
    BLOCK_GATE.store(false, Ordering::Release);
    assert_eq!(
        gate_req.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(1))
    );
    drop(gate_req);

    // 4. Request cancellation with in-flight shared scalar map.
    assert_eq!(
        call_int(
            &handle,
            sender,
            &cancel_h,
            &[MessageValue::Pid(recv_a.encode_capability())]
        ),
        1
    );
    let cancel_deadline = Instant::now() + Duration::from_secs(5);
    while handle.metrics().queued_messages > 0 || handle.metrics().requests_active > 0 {
        assert!(Instant::now() < cancel_deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(call_int(&handle, sender, &len_h, &[]), n);

    // 5. Sender exits first: physical HAMT nodes held by recv_a & recv_b MUST NOT
    //    refund early; receivers keep reading and performing COW updates cleanly.
    let tenant_baseline_no_actors = tenant.used().bytes;
    handle.stop(tight_recv).unwrap();
    handle.stop(full_recv).unwrap();
    // Stop sender while recv_a and recv_b still hold the shared HAMT subtrees.
    handle.stop(sender).unwrap();
    let stop_deadline = Instant::now() + Duration::from_secs(5);
    while handle.snapshot(sender).is_ok()
        || handle.snapshot(tight_recv).is_ok()
        || handle.snapshot(full_recv).is_ok()
    {
        assert!(Instant::now() < stop_deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    // Give background HamtReaper a moment to flush any unshared nodes from sender.
    std::thread::sleep(Duration::from_millis(10));
    let tenant_after_sender_exit = tenant.used().bytes;
    assert!(
        tenant_after_sender_exit >= map_subtree_bytes,
        "physical HAMT bytes ({map_subtree_bytes}) must remain accounted while receivers hold shared subtrees (tenant={tenant_after_sender_exit}, prev={tenant_baseline_no_actors})"
    );

    // Receivers can still read all entries AND perform COW updates even with inplace flag
    // (verifying foreign-owned unique subtrees still copy on write cleanly!).
    assert_eq!(call_int(&handle, recv_b, &len_h, &[]), n);
    assert_eq!(
        call_int(&handle, recv_b, &get_h, &[MessageValue::Int(512)]),
        512 * 10 + 7
    );
    assert_eq!(
        call_int(
            &handle,
            recv_b,
            &mutate_h,
            &[
                MessageValue::Int(512),
                MessageValue::Int(888_888),
                MessageValue::Int(1),
            ]
        ),
        n
    );
    assert_eq!(
        call_int(&handle, recv_b, &get_h, &[MessageValue::Int(512)]),
        888_888
    );
    assert_eq!(
        call_int(&handle, recv_a, &get_h, &[MessageValue::Int(512)]),
        512 * 10 + 7
    );

    // Stop final holders: every node must refund exactly once across all 3 levels.
    handle.stop(recv_a).unwrap();
    handle.stop(recv_b).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);

    drop((handle, scheduler, actor_mod, child_mod, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
