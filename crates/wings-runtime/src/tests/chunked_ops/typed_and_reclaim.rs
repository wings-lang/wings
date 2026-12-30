use super::*;

unsafe extern "C" fn large_map_sender(
    state: i64,
    target: i64,
    count: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut map = 0u64;
        let status = heap_call(context, HEAP_MAP_EMPTY, 0, &mut map);
        if status != STATUS_OK {
            return status;
        }
        for k in 0..count {
            let status = checkpoint(context);
            if status != STATUS_OK {
                return status;
            }
            let frame = ShadowFrame {
                previous: (*context).roots,
                slots: &map,
                count: 1,
            };
            (*context).roots = &frame;
            let args = [map as i64, k, k * 5 + 3];
            let mut next = 0u64;
            let status = heap_call(
                context,
                HEAP_MAP_SET | HEAP_OP_INPLACE_FLAG,
                args.as_ptr() as usize as u64,
                &mut next,
            );
            (*context).roots = frame.previous;
            if status != STATUS_OK {
                return status;
            }
            map = next;
        }
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &map,
            count: 1,
        };
        (*context).roots = &frame;
        let send_arg = map as i64;
        let req = EffectRequest {
            operation: EFFECT_SEND_ACTOR,
            target,
            handler: wings_abi::encode_actor_handler(0, 0).unwrap(),
            arguments: &send_arg,
            count: 1,
            context_count: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
            callback: 0,
            timeout_ms: 0,
        };
        let mut out = 0i64;
        let status = effect_call(context, &req, &mut out);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: state + 1,
            reply: count,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn large_map_receiver(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` and imported `map<int, int>` in `a0`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut len = 0u64;
        let status = heap_call(context, HEAP_MAP_LEN, a0 as u64, &mut len);
        if status != STATUS_OK {
            return status;
        }
        for k in 0..len as i64 {
            let status = checkpoint(context);
            if status != STATUS_OK {
                return status;
            }
            let args = [a0, k, 0];
            let mut val = 0u64;
            let status = heap_call(
                context,
                HEAP_MAP_GET,
                args.as_ptr() as usize as u64,
                &mut val,
            );
            if status != STATUS_OK {
                return status;
            }
            if val as i64 != k * 5 + 3 {
                (*context).output = ScalarOutput {
                    state: -1,
                    reply: 0,
                };
                return STATUS_OK;
            }
        }
        (*context).output = ScalarOutput {
            state: len as i64,
            reply: 0,
        };
        STATUS_OK
    }
}

fn large_map_pair_modules() -> (ScalarModule, ScalarModule) {
    let schemas = wings_abi::TypeSchemas {
        records: Vec::new(),
        lists: Vec::new(),
        maps: vec![MapSchema {
            key: ValueType::Int,
            value: ValueType::Int,
        }],
    };
    let mut sender = module();
    let sdata = Arc::get_mut(&mut sender.inner).unwrap();
    sdata.manifest.process = "LargeMapSender".into();
    sdata.manifest.schemas = schemas.clone();
    sdata.manifest.handlers = vec![Handler {
        public: true,
        source_line: None,
        name: "SendMap".into(),
        kind: HandlerKind::Request,
        parameters: vec![
            ("target".into(), ValueType::Pid),
            ("count".into(), ValueType::Int),
        ],
        reply: Some(ValueType::Int),
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    }];
    sdata.entries = vec![large_map_sender as ScalarEntry].into_boxed_slice();
    sdata.manifest.validate().unwrap();

    let mut receiver = module();
    let rdata = Arc::get_mut(&mut receiver.inner).unwrap();
    rdata.manifest.process = "LargeMapReceiver".into();
    rdata.manifest.schemas = schemas;
    rdata.manifest.handlers = vec![
        Handler {
            public: true,
            source_line: None,
            name: "RecvMap".into(),
            kind: HandlerKind::Message,
            parameters: vec![("m".into(), ValueType::MapRef(0))],
            reply: None,
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "Get".into(),
            kind: HandlerKind::Request,
            parameters: Vec::new(),
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
    ];
    rdata.entries = vec![
        large_map_receiver as ScalarEntry,
        buf_receiver_get as ScalarEntry,
    ]
    .into_boxed_slice();
    rdata.manifest.validate().unwrap();
    (sender, receiver)
}

#[test]
fn single_worker_heartbeat_advances_during_large_typed_message_transfer() {
    let total = Resources {
        bytes: 128 << 20,
        processes: 16,
        messages: 64,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(total);
    let tenant = runtime.tenant_accounted(total).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 64,
            slice_steps: 256,
            quantum: Duration::from_millis(1),
            transfer_budget: MessageTransferBudget {
                max_nodes: 32_768,
                max_bytes: MAX_BYTES,
            },
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let hb_mod = heartbeat_module();
    let (sender_mod, recv_mod) = large_map_pair_modules();
    handle
        .register_modules(&[recv_mod.clone(), sender_mod.clone(), hb_mod.clone()])
        .unwrap();

    let actor_limits = Resources {
        bytes: 32 << 20,
        processes: 1,
        messages: 16,
        requests: 16,
    };
    let hb_pid = handle.spawn(&hb_mod, actor_limits).unwrap();
    let sender_pid = handle
        .spawn_with_heap(&sender_mod, actor_limits, 128)
        .unwrap();
    let recv_pid = handle
        .spawn_with_heap(&recv_mod, actor_limits, 128)
        .unwrap();

    let ping = hb_mod.handler("Ping").unwrap();
    let send_map = sender_mod.handler("SendMap").unwrap();
    let recv_get = recv_mod.handler("Get").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let hb_thread = run_heartbeat_loop(handle.clone(), hb_pid, ping.clone(), stop.clone());

    let entries = 8_192i64;
    let mut req = handle
        .request_values(
            sender_pid,
            &send_map,
            &[
                MessageValue::Pid(recv_pid.encode_capability()),
                MessageValue::Int(entries),
            ],
            5_000_000,
            Duration::from_secs(15),
        )
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(15)).unwrap(),
        Some(RequestOutcome::Reply(entries))
    );
    drop(req);

    let mut check = handle
        .request(recv_pid, &recv_get, &[], 5_000_000, Duration::from_secs(10))
        .unwrap();
    assert_eq!(
        check.wait(Duration::from_secs(10)).unwrap(),
        Some(RequestOutcome::Reply(entries))
    );
    drop(check);

    stop.store(true, Ordering::Release);
    let (hb_count, mut hb_latencies) = hb_thread.join().unwrap();
    let hb_p99 = p99_micros(&mut hb_latencies);
    assert!(
        hb_count >= 5,
        "heartbeat should advance during 8,192-entry typed map transfer (count={hb_count}, p99={hb_p99}us)"
    );
    assert!(
        hb_p99 < 250_000,
        "heartbeat p99 must stay bounded during large typed message transfer (p99={hb_p99}us)"
    );

    handle.stop(sender_pid).unwrap();
    handle.stop(recv_pid).unwrap();
    handle.stop(hb_pid).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((
        ping, send_map, recv_get, hb_mod, sender_mod, recv_mod, handle, scheduler, tenant,
    ));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slack_buffer_chunked_share_cancel_budget_and_quota_preserve_snapshot_and_baseline() {
    let limit = Resources {
        bytes: 16 << 20,
        processes: 8,
        messages: 8,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = crate::aot_heap::AotHeap::new(&process, 16).unwrap();
    heap.set_transfer_budget(MessageTransferBudget {
        max_nodes: 1024,
        max_bytes: MAX_BYTES,
    })
    .unwrap();

    // Build a string with guaranteed Vec growth slack via repeated in-place
    // concat so `prepare_share_buffer` returns `NeedsChunkedCopy`.
    let flag = AtomicU32::new(0);
    let mut suspend_count = 0usize;
    unsafe extern "C" fn count_and_resume(context: *mut ScalarContext) -> u32 {
        // SAFETY: Test binds `context.data` to `&mut usize` suspend counter.
        unsafe {
            let count = &mut *(*context).data.cast::<usize>();
            *count += 1;
            (*context).slice_remaining = 32;
            STATUS_OK
        }
    }
    let mut ctx = ScalarContext {
        control: &flag,
        remaining_steps: 200_000,
        slice_remaining: 32,
        slow_path: Some(count_and_resume),
        data: std::ptr::from_mut(&mut suspend_count).cast(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: Some(crate::aot_heap::heap_call),
        heap_data: std::ptr::from_mut(&mut *heap).cast(),
        heap_slots: std::ptr::null_mut(),
        heap_free_bits: std::ptr::null_mut(),
        heap_capacity: 0,
        heap_free_hint: 0,
        heap_inline_allocs: 0,
        heap_inline_reuses: 0,
        heap_empty_list: 0,
        self_pid: 0,
        effect_call: None,
        output: ScalarOutput::default(),
        fault_stack: wings_abi::FaultStack::default(),
    };
    let seed = vec![b'A'; 4096];
    let lit_args = [seed.as_ptr() as usize as i64, seed.len() as i64, 0];
    let mut acc = 0u64;
    let mut chunk = 0u64;
    // SAFETY: `ctx` is bound to `heap` with live `seed` and writable outputs.
    unsafe {
        assert_eq!(
            crate::aot_heap::heap_call(
                &mut ctx,
                HEAP_STRING_LITERAL,
                lit_args.as_ptr() as usize as u64,
                &mut acc,
            ),
            STATUS_OK
        );
        assert_eq!(
            crate::aot_heap::heap_call(
                &mut ctx,
                HEAP_STRING_LITERAL,
                lit_args.as_ptr() as usize as u64,
                &mut chunk,
            ),
            STATUS_OK
        );
        // 130 * 4 KiB = 524,288 B + 4 KiB = 528,384 B (just past 512 KiB doubling
        // boundary -> Vec capacity ~1 MiB, so slack > 400 KiB!).
        for _ in 0..130 {
            let args = [acc as i64, chunk as i64, 0];
            let mut next = 0u64;
            assert_eq!(
                crate::aot_heap::heap_call(
                    &mut ctx,
                    wings_abi::HEAP_CONCAT_STRINGS | HEAP_OP_INPLACE_FLAG,
                    args.as_ptr() as usize as u64,
                    &mut next,
                ),
                STATUS_OK
            );
            acc = next;
        }
    }
    let expected_len = 131 * 4096;
    heap.commit_typed(ValueType::StringRef, acc as i64).unwrap();
    let baseline = [process.used(), tenant.used(), runtime.used()];

    // 1. Mid-operation cancellation after a few 8 KiB chunks.
    struct CancelAfter {
        remaining_suspends: usize,
        flag: *const AtomicU32,
    }
    unsafe extern "C" fn cancel_after_k(context: *mut ScalarContext) -> u32 {
        // SAFETY: Test binds `context.data` to `&mut CancelAfter`.
        unsafe {
            let st = &mut *(*context).data.cast::<CancelAfter>();
            if st.remaining_suspends == 0 {
                (*st.flag).store(wings_abi::CONTROL_CANCELLED, Ordering::Release);
                return STATUS_CANCELLED;
            }
            st.remaining_suspends -= 1;
            (*context).slice_remaining = 32;
            STATUS_OK
        }
    }
    let mut cancel_state = CancelAfter {
        remaining_suspends: 4,
        flag: &flag,
    };
    ctx.heap_data = std::ptr::from_mut(&mut *heap).cast();
    ctx.slow_path = Some(cancel_after_k);
    ctx.data = std::ptr::from_mut(&mut cancel_state).cast();
    ctx.remaining_steps = 100_000;
    ctx.slice_remaining = 32;
    let mut args = [acc as i64];
    // SAFETY: `ctx` is bound to `heap` with committed `acc`.
    let cancel_res = unsafe { crate::aot_heap::export_buffers(&mut ctx, &mut args, 0, 1) };
    assert_eq!(cancel_res.err(), Some(STATUS_CANCELLED));
    assert_eq!([process.used(), tenant.used(), runtime.used()], baseline);

    // 2. Mid-operation step budget exhaustion.
    flag.store(0, Ordering::Release);
    suspend_count = 0;
    ctx.slow_path = Some(count_and_resume);
    ctx.data = std::ptr::from_mut(&mut suspend_count).cast();
    ctx.remaining_steps = 100; // < expected_len / 256 (2096 steps)
    ctx.slice_remaining = 32;
    let mut args = [acc as i64];
    // SAFETY: `ctx` is bound to `heap` with committed `acc`.
    let budget_res = unsafe { crate::aot_heap::export_buffers(&mut ctx, &mut args, 0, 1) };
    assert_eq!(budget_res.err(), Some(STATUS_BUDGET_EXHAUSTED));
    assert!(
        suspend_count >= 2,
        "chunked copy must yield between <=8 KiB chunks (suspends={suspend_count})"
    );
    assert_eq!([process.used(), tenant.used(), runtime.used()], baseline);

    // 3. Peak-reservation quota exhaustion at each level (Process, Tenant, Runtime).
    for level in [&process, &tenant, &runtime] {
        let blocker = level
            .reserve_bytes(level.limit().bytes - level.used().bytes - 64)
            .unwrap();
        let before = [process.used(), tenant.used(), runtime.used()];
        ctx.remaining_steps = 100_000;
        ctx.slice_remaining = 32;
        let mut args = [acc as i64];
        // SAFETY: `ctx` is bound to `heap` with committed `acc`.
        let quota_res = unsafe { crate::aot_heap::export_buffers(&mut ctx, &mut args, 0, 1) };
        assert_eq!(quota_res.err(), Some(STATUS_HEAP_EXHAUSTED));
        assert_eq!([process.used(), tenant.used(), runtime.used()], before);
        drop(blocker);
    }
    assert_eq!([process.used(), tenant.used(), runtime.used()], baseline);

    // 4. Subsequent full export succeeds with bounded <=8 KiB chunks, preserves
    //    exact original content, and refunds slack + peak bytes cleanly.
    suspend_count = 0;
    ctx.remaining_steps = 100_000;
    ctx.slice_remaining = 32;
    let mut args = [acc as i64];
    // SAFETY: `ctx` is bound to `heap` with committed `acc`.
    let payload = unsafe { crate::aot_heap::export_buffers(&mut ctx, &mut args, 0, 1) }.unwrap();
    assert_eq!(payload.as_slice().len(), expected_len);
    assert!(payload.as_slice().iter().all(|&b| b == b'A'));
    assert!(
        suspend_count >= expected_len / BYTE_WORK_CHUNK_BYTES - 1,
        "copy should yield at <=8 KiB boundaries (suspends={suspend_count})"
    );
    drop(payload);
    drop(heap);
    drop((process, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn hamt_reaper_is_bounded_and_refunds_only_after_deallocation() {
    let limit = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();

    // 1. Rollback on cancellation, budget exhaustion, and quota failure during
    //    `PreparedMap::from_bulk_entries` leaves zero leaked bytes.
    let mut entries: Vec<MapEntry> = (0u64..4_096)
        .map(|k| MapEntry {
            hash: hash_scalar_key(k),
            key: k,
            value: k * 7,
        })
        .collect();
    let mut calls = 0usize;
    assert_eq!(
        PreparedMap::from_bulk_entries(0, &mut entries.clone(), &process, &mut || {
            calls += 1;
            if calls >= 10 {
                Err(STATUS_CANCELLED)
            } else {
                Ok(())
            }
        })
        .err(),
        Some(STATUS_CANCELLED)
    );
    assert_eq!(process.used(), Resources::default());
    assert_eq!(tenant.used(), Resources::default());
    assert_eq!(runtime.used(), Resources::default());

    for restricted in [&process, &tenant, &runtime] {
        let blocker = restricted
            .reserve_bytes(restricted.limit().bytes - 4096)
            .unwrap();
        let before = [process.used(), tenant.used(), runtime.used()];
        assert_eq!(
            PreparedMap::from_bulk_entries(0, &mut entries.clone(), &process, &mut || Ok(())).err(),
            Some(STATUS_HEAP_EXHAUSTED)
        );
        assert_eq!([process.used(), tenant.used(), runtime.used()], before);
        drop(blocker);
    }

    // 2. Drop a large map under an active `ReaperScope`: at most one chunk is
    //    freed synchronously, remaining nodes stay charged until actually freed
    //    by `drain_chunk`, and all three account levels return to zero after drain.
    let wakes = Arc::new(AtomicU64::new(0));
    let wakes_clone = Arc::clone(&wakes);
    let reaper = HamtReaper::new(Some(Arc::new(move || {
        wakes_clone.fetch_add(1, Ordering::Relaxed);
    })));
    let mut heap = RecordHeap::new_elastic(&process, 8, 64, 3).unwrap();
    let prepared =
        PreparedMap::from_bulk_entries(0, &mut entries, &process, &mut || Ok(())).unwrap();
    let mut pending = Some(prepared);
    let mut cursor = 0;
    loop {
        if let Some(_r) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
            break;
        }
    }
    let peak_bytes = runtime.used().bytes;
    assert!(peak_bytes > 100_000);

    {
        let _scope = ReaperScope::enter(&reaper);
        drop(heap);
    }
    assert!(
        reaper.has_pending(),
        "large HAMT drop must offload frontier"
    );
    assert!(wakes.load(Ordering::Relaxed) >= 1);
    let queued_bytes = runtime.used().bytes;
    assert!(
        queued_bytes > 0 && queued_bytes < peak_bytes,
        "queued nodes must remain charged until actually freed (queued={queued_bytes}, peak={peak_bytes})"
    );
    assert_eq!(process.used().bytes, queued_bytes);
    assert_eq!(tenant.used().bytes, queued_bytes);

    let mut chunks = 0usize;
    let mut prev_bytes = queued_bytes;
    while reaper.has_pending() {
        let popped = reaper.drain_chunk(MAP_RELEASE_CHUNK);
        assert!(popped <= MAP_RELEASE_CHUNK);
        let cur_bytes = runtime.used().bytes;
        assert!(cur_bytes <= prev_bytes);
        prev_bytes = cur_bytes;
        chunks += 1;
    }
    assert!(chunks > 1, "large HAMT should drain across multiple chunks");
    assert_eq!(reaper.pending_nodes(), 0);
    assert_eq!(process.used(), Resources::default());
    assert_eq!(tenant.used(), Resources::default());
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn typed_value_chunked_validation_respects_batch_limit_cancel_and_cached_stats() {
    let entries: Vec<(TypedValue, TypedValue)> = (0i64..4_096)
        .map(|k| (TypedValue::Int(k), TypedValue::Int(k * 2)))
        .collect();
    let map_val = TypedValue::Map(entries);
    let stats = TypedValueStats::compute(&map_val);
    assert_eq!(stats.nodes, 1 + 2 * 4_096);
    assert_eq!(stats.max_depth, 1);
    assert_eq!(stats.byte_size, map_val.byte_size());

    let map_schemas = [MapSchema {
        key: ValueType::Int,
        value: ValueType::Int,
    }];
    let schemas = SchemaSet::new(&[], &[], &map_schemas);
    let budget = MessageTransferBudget {
        max_nodes: 16_384,
        max_bytes: MAX_BYTES,
    };

    // 1. Full chunked validation invokes checkpoint every `VALIDATE_BATCH_NODES` (64).
    let mut checkpoints = 0usize;
    let mut nodes = 0usize;
    let mut total_bytes = 0usize;
    map_val
        .validate_against_budget_chunked(
            ValueType::MapRef(0),
            schemas,
            0,
            &mut nodes,
            &mut total_bytes,
            budget,
            &mut || {
                checkpoints += 1;
                Ok(())
            },
        )
        .unwrap();
    assert_eq!(nodes, 1 + 2 * 4_096);
    assert!(
        checkpoints >= (1 + 2 * 4_096) / VALIDATE_BATCH_NODES - 1,
        "chunked validator must checkpoint every {VALIDATE_BATCH_NODES} nodes (got {checkpoints})"
    );

    // 2. Cancellation halts promptly on the requested batch boundary.
    let mut cancel_checks = 0usize;
    let mut nodes = 0usize;
    let mut total_bytes = 0usize;
    let err = map_val
        .validate_against_budget_chunked(
            ValueType::MapRef(0),
            schemas,
            0,
            &mut nodes,
            &mut total_bytes,
            budget,
            &mut || {
                cancel_checks += 1;
                if cancel_checks == 5 {
                    Err(STATUS_CANCELLED)
                } else {
                    Ok(())
                }
            },
        )
        .unwrap_err();
    assert_eq!(err, TypedValidateError::Interrupted(STATUS_CANCELLED));
    assert!(
        nodes <= 5 * VALIDATE_BATCH_NODES + 1,
        "cancelled validation should stop near batch 5 (visited {nodes} nodes)"
    );

    // 3. Depth, node-limit, byte-limit, and type checks remain intact.
    let mut deep = TypedValue::Int(1);
    for _ in 0..=MAX_LIST_DEPTH {
        deep = TypedValue::List(vec![deep]);
    }
    let list_schemas = [ValueType::ListRef(0)];
    let mut n = 0;
    let mut b = 0;
    assert!(matches!(
        deep.validate_against_budget_chunked(
            ValueType::ListRef(0),
            SchemaSet::new(&[], &list_schemas, &[]),
            0,
            &mut n,
            &mut b,
            budget,
            &mut || Ok(()),
        ),
        Err(TypedValidateError::DepthExceeded { .. })
    ));

    let mut n = 0;
    let mut b = 0;
    assert_eq!(
        map_val.validate_against_budget_chunked(
            ValueType::MapRef(0),
            schemas,
            0,
            &mut n,
            &mut b,
            MessageTransferBudget::default(),
            &mut || Ok(()),
        ),
        Err(TypedValidateError::NodesExceeded {
            requested: 1 + 2 * 4_096,
            limit: 1_024,
        })
    );

    let mut n = 0;
    let mut b = 0;
    assert_eq!(
        TypedValue::Buffer(TypedBuffer::Bytes(vec![0u8; 256])).validate_against_budget_chunked(
            ValueType::BytesRef,
            SchemaSet::EMPTY,
            0,
            &mut n,
            &mut b,
            MessageTransferBudget {
                max_nodes: 16,
                max_bytes: 128,
            },
            &mut || Ok(()),
        ),
        Err(TypedValidateError::BytesExceeded {
            requested: 256,
            limit: 128,
        })
    );

    // 4. `from_entries_with_stats` accounts accurately and refunds to zero.
    let limit = Resources {
        bytes: 8 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let payload = TypedListPayload::from_entries_with_stats(
        &process,
        vec![TypedListEntry {
            arg_index: 0,
            value: map_val,
            stats,
            origin: None,
        }],
        None,
    )
    .unwrap();
    assert!(process.used().bytes >= stats.byte_size as u64);
    drop(payload);
    drop((process, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
