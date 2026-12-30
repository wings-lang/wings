use super::*;

#[test]
fn shared_scalar_map_covers_tell_ask_direct_and_deferred_reply_spawn_and_fanout() {
    for (val_ty, build_mode) in [(ValueType::Int, 0i64), (ValueType::Bool, 1i64)] {
        let budget = MessageTransferBudget::new(8_192, 2 << 20).unwrap();
        let quota = Resources {
            bytes: 128 << 20,
            processes: 64,
            messages: 256,
            requests: 128,
        };
        let runtime = ResourceAccount::runtime(quota);
        let tenant = runtime.tenant_accounted(quota).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 64,
                requests: 64,
                transfer_budget: budget,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let (actor_mod, child_mod) = build_map_actor_pair(val_ty);
        handle
            .register_modules(&[actor_mod.clone(), child_mod.clone()])
            .unwrap();
        handle
            .set_actor_policy(
                &child_mod,
                ActorSpawnPolicy {
                    heap_records: Some(256),
                    limits: Some(Resources {
                        bytes: 16 << 20,
                        processes: 1,
                        messages: 32,
                        requests: 16,
                    }),
                    outbound_tcp_policy: None,
                },
            )
            .unwrap();

        let build_h = actor_mod.handler("Build").unwrap();
        let send_h = actor_mod.handler("SendStateTo").unwrap();
        let ask_h = actor_mod.handler("AskEcho").unwrap();
        let spawn_h = actor_mod.handler("SpawnChildWithState").unwrap();
        let len_h = actor_mod.handler("Len").unwrap();
        let get_h = actor_mod.handler("GetKey").unwrap();
        let ret_h = actor_mod.handler("ReturnState").unwrap();
        let child_len_h = child_mod.handler("Len").unwrap();
        let child_get_h = child_mod.handler("GetKey").unwrap();

        let n = 1_024i64;
        let expected_val = |k: i64| if build_mode == 1 { k & 1 } else { k * 10 + 7 };

        let sender = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
        assert_eq!(
            call_int(
                &handle,
                sender,
                &build_h,
                &[MessageValue::Int(n), MessageValue::Int(build_mode)]
            ),
            n
        );

        // 1. Direct external reply returns SharedScalarMap of length `n`.
        let mut ext_req = handle
            .request(sender, &ret_h, &[], 2_000_000, Duration::from_secs(5))
            .unwrap();
        match ext_req.wait(Duration::from_secs(5)).unwrap() {
            Some(RequestOutcome::ReplyTypedList(reply)) => {
                assert_eq!(reply.len(), n as usize);
                assert!(matches!(reply.value(), TypedValue::SharedScalarMap(_)));
            }
            other => panic!("expected ReplyTypedList(SharedScalarMap), got {other:?}"),
        }
        drop(ext_req);

        // 2. Parameterized `spawn` passes shared scalar map into child init.
        let child_cap = call_int(&handle, sender, &spawn_h, &[]);
        let child_pid = sender.decode_peer(child_cap).unwrap();
        assert_eq!(call_int(&handle, child_pid, &child_len_h, &[]), n);
        for k in [0, 1, 7, 511, 1023] {
            assert_eq!(
                call_int(&handle, child_pid, &child_get_h, &[MessageValue::Int(k)]),
                expected_val(k)
            );
        }

        // 3. `tell` and 1-to-8 fanout.
        let mut fanout_pids = Vec::new();
        for _ in 0..8 {
            let pid = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
            assert_eq!(
                call_int(
                    &handle,
                    sender,
                    &send_h,
                    &[
                        MessageValue::Pid(pid.encode_capability()),
                        MessageValue::Int(0),
                    ]
                ),
                0
            );
            fanout_pids.push(pid);
        }
        for &pid in &fanout_pids {
            wait_len(&handle, pid, &len_h, n);
            for k in [0, 1, 512, 1023] {
                assert_eq!(
                    call_int(&handle, pid, &get_h, &[MessageValue::Int(k)]),
                    expected_val(k)
                );
            }
        }

        // 4. `ask` + direct reply AND `ask` + deferred reply (`DeferReply` + `CompleteReply`).
        let echo_peer = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
        for deferred in [0i64, 1i64] {
            // Reset sender to empty before receiving echoed map back via `OnEcho`.
            let caller = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
            assert_eq!(
                call_int(
                    &handle,
                    caller,
                    &build_h,
                    &[MessageValue::Int(n), MessageValue::Int(build_mode)]
                ),
                n
            );
            // Clear caller state to 0 after asking? No, ask sends caller's state to echo_peer,
            // echo_peer echoes it back, and we also verify echo_peer received it and OnEcho ran.
            let mut req_id_req = handle
                .request_values(
                    caller,
                    &ask_h,
                    &[
                        MessageValue::Pid(echo_peer.encode_capability()),
                        MessageValue::Int(deferred),
                    ],
                    2_000_000,
                    Duration::from_secs(5),
                )
                .unwrap();
            assert!(matches!(
                req_id_req.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Reply(id)) if id > 0
            ));
            drop(req_id_req);
            // Wait until echo_peer stored the map and caller's completion ran.
            wait_len(&handle, echo_peer, &len_h, n);
            // Reset echo_peer isn't needed; wait until OnEcho has processed on caller by
            // checking queued messages drain to 0.
            let deadline = Instant::now() + Duration::from_secs(5);
            while handle.metrics().queued_messages > 0 || handle.metrics().requests_active > 0 {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for ask echo completion"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(call_int(&handle, echo_peer, &len_h, &[]), n);
            assert_eq!(call_int(&handle, caller, &len_h, &[]), n);
            for k in [0, 1, 511, 1023] {
                assert_eq!(
                    call_int(&handle, caller, &get_h, &[MessageValue::Int(k)]),
                    expected_val(k)
                );
            }
        }

        drop((handle, scheduler, actor_mod, child_mod, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn shared_scalar_map_o1_transfer_allocates_zero_hamt_nodes_across_sizes() {
    let budget = MessageTransferBudget::new(65_536, 4 << 20).unwrap();
    let quota = Resources {
        bytes: 256 << 20,
        processes: 32,
        messages: 128,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(quota);
    let tenant = runtime.tenant_accounted(quota).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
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
    let ask_h = actor_mod.handler("AskEcho").unwrap();
    let len_h = actor_mod.handler("Len").unwrap();
    let ret_h = actor_mod.handler("ReturnState").unwrap();

    let sender = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
    let receiver = handle.spawn_with_heap(&actor_mod, quota, 256).unwrap();
    // Warm up both actors' heaps, coroutine stacks, and ask/tell paths once so
    // steady-state deltas reflect map transfer only.
    assert_eq!(call_int(&handle, receiver, &len_h, &[]), 0);
    assert_eq!(
        call_int(
            &handle,
            sender,
            &send_h,
            &[
                MessageValue::Pid(receiver.encode_capability()),
                MessageValue::Int(0),
            ]
        ),
        0
    );
    let mut warm_ask = handle
        .request_values(
            sender,
            &ask_h,
            &[
                MessageValue::Pid(receiver.encode_capability()),
                MessageValue::Int(0),
            ],
            2_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(matches!(
        warm_ask.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(id)) if id > 0
    ));
    drop(warm_ask);
    let warm_deadline = Instant::now() + Duration::from_secs(5);
    while handle.metrics().queued_messages > 0 || handle.metrics().requests_active > 0 {
        assert!(Instant::now() < warm_deadline);
        std::thread::sleep(Duration::from_millis(1));
    }

    for n in [32i64, 512, 4_096, 16_384] {
        assert_eq!(
            call_int(
                &handle,
                sender,
                &build_h,
                &[MessageValue::Int(n), MessageValue::Int(0)]
            ),
            n
        );
        // Ensure previous map cleanup finished before measuring transfer delta.
        let idle_deadline = Instant::now() + Duration::from_secs(5);
        while handle.metrics().queued_messages > 0 {
            assert!(Instant::now() < idle_deadline);
            std::thread::sleep(Duration::from_millis(1));
        }

        let sender_bytes_before = handle.snapshot(sender).unwrap().resources.bytes;
        let recv_bytes_before = handle.snapshot(receiver).unwrap().resources.bytes;

        let started = Instant::now();
        for _ in 0..4 {
            assert_eq!(
                call_int(
                    &handle,
                    sender,
                    &send_h,
                    &[
                        MessageValue::Pid(receiver.encode_capability()),
                        MessageValue::Int(0),
                    ]
                ),
                0
            );
        }
        let mut ask_req = handle
            .request_values(
                sender,
                &ask_h,
                &[
                    MessageValue::Pid(receiver.encode_capability()),
                    MessageValue::Int(0),
                ],
                2_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        assert!(matches!(
            ask_req.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(id)) if id > 0
        ));
        drop(ask_req);
        // Wait until all queued tells and the ask completion have executed.
        let done_deadline = Instant::now() + Duration::from_secs(5);
        while handle.metrics().queued_messages > 0 || handle.metrics().requests_active > 0 {
            assert!(Instant::now() < done_deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(call_int(&handle, receiver, &len_h, &[]), n);
        let elapsed_us = started.elapsed().as_micros();

        let sender_bytes_after = handle.snapshot(sender).unwrap().resources.bytes;
        let recv_bytes_after = handle.snapshot(receiver).unwrap().resources.bytes;
        let sender_delta = sender_bytes_after.saturating_sub(sender_bytes_before);
        let recv_delta = recv_bytes_after.saturating_sub(recv_bytes_before);
        // Neither sender nor receiver allocates HAMT nodes during transfer (a 16,384-entry
        // HAMT exceeds 500 KiB; steady-state transfer adds only O(1) slot metadata).
        assert!(
            sender_delta <= 4096,
            "sender allocated {sender_delta} bytes transferring {n}-entry shared map"
        );
        assert!(
            recv_delta <= 4096,
            "receiver allocated {recv_delta} bytes importing {n}-entry shared map"
        );

        // Verify sender and receiver share the exact same HAMT root pointer.
        let mut r1 = handle
            .request(sender, &ret_h, &[], 2_000_000, Duration::from_secs(5))
            .unwrap();
        let mut r2 = handle
            .request(receiver, &ret_h, &[], 2_000_000, Duration::from_secs(5))
            .unwrap();
        let Some(RequestOutcome::ReplyTypedList(rep1)) = r1.wait(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected reply 1");
        };
        let Some(RequestOutcome::ReplyTypedList(rep2)) = r2.wait(Duration::from_secs(5)).unwrap()
        else {
            panic!("expected reply 2");
        };
        match (rep1.value(), rep2.value()) {
            (TypedValue::SharedScalarMap(a), TypedValue::SharedScalarMap(b)) => {
                assert!(
                    a.root.as_ref().unwrap().ptr_eq(b.root.as_ref().unwrap()),
                    "sender and receiver must share the exact same HAMT root for {n} entries"
                );
                assert!(a.root.as_ref().unwrap().strong_count() >= 4);
                eprintln!(
                    "P1-1 shared_scalar_map size={n} subtree={} B (4x tell + 1x ask): {elapsed_us} us, sender_delta={sender_delta} B, recv_delta={recv_delta} B",
                    a.subtree_bytes()
                );
            }
            other => panic!("expected SharedScalarMap replies, got {other:?}"),
        }
    }

    drop((handle, scheduler, actor_mod, child_mod, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
