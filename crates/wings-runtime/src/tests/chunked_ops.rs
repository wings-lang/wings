//! P0-1 acceptance tests: chunked preemption/cancellation checks and exact
//! three-level accounting across large buffer sharing, 65,536-entry HAMT
//! lifecycle/reaper teardown, and large typed-message charging/validation.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use wings_abi::{
    EFFECT_SEND_ACTOR, EffectRequest, HEAP_FILL_BYTES, HEAP_MAP_EMPTY, HEAP_MAP_GET, HEAP_MAP_LEN,
    HEAP_MAP_SET, HEAP_OP_INPLACE_FLAG, HEAP_STRING_LITERAL, HandlerKind, MAX_LIST_DEPTH,
    MapSchema, STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED, STATUS_HEAP_EXHAUSTED,
    STATUS_INVALID_CONTROL, STATUS_OK, ScalarContext, ScalarEntry, ScalarOutput, SchemaSet,
    ShadowFrame, ValueType,
};
use wings_artifact::Handler;

use super::*;
use crate::heap::map::{MAP_RELEASE_CHUNK, MapEntry, hash_scalar_key};
use crate::heap::{
    BYTE_WORK_CHUNK_BYTES, HamtReaper, MAX_BYTES, PreparedMap, ReaperScope, RecordHeap,
};
use crate::message_values::{
    MessageTransferBudget, TypedBuffer, TypedListEntry, TypedListPayload, TypedValidateError,
    TypedValue, TypedValueStats, VALIDATE_BATCH_NODES,
};

fn p99_micros(samples: &mut [u64]) -> u64 {
    if samples.is_empty() {
        return 0;
    }
    samples.sort_unstable();
    let idx = ((samples.len() as f64) * 0.99).ceil() as usize;
    samples[idx.saturating_sub(1).min(samples.len() - 1)]
}

unsafe extern "C" fn heartbeat_ping(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let next = state + 1;
    // SAFETY: Runtime passes a valid exclusive `ScalarContext` for this handler.
    unsafe {
        (*context).output = ScalarOutput {
            state: next,
            reply: next,
        };
    }
    STATUS_OK
}

fn heartbeat_module() -> ScalarModule {
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.process = "Heartbeat".into();
    data.manifest.handlers = vec![Handler {
        public: true,
        source_line: None,
        name: "Ping".into(),
        kind: HandlerKind::Request,
        parameters: Vec::new(),
        reply: Some(ValueType::Int),
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    }];
    data.entries = vec![heartbeat_ping as ScalarEntry].into_boxed_slice();
    data.manifest.validate().unwrap();
    module
}

/// Spawns a background heartbeat pinger that measures per-ping latencies until
/// `stop` is set, returning `(completed_count, latencies_us)`.
fn run_heartbeat_loop(
    handle: SchedulerHandle,
    heartbeat_pid: SchedulerPid,
    ping: HandlerId,
    stop: Arc<AtomicBool>,
) -> std::thread::JoinHandle<(u64, Vec<u64>)> {
    std::thread::spawn(move || {
        let mut count = 0u64;
        let mut latencies_us = Vec::with_capacity(256);
        while !stop.load(Ordering::Acquire) {
            let started = Instant::now();
            match handle.request(heartbeat_pid, &ping, &[], 256, Duration::from_secs(5)) {
                Ok(mut req) => {
                    if let Ok(Some(RequestOutcome::Reply(_))) = req.wait(Duration::from_secs(5)) {
                        count += 1;
                        latencies_us.push(started.elapsed().as_micros() as u64);
                    }
                }
                Err(_) => break,
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        (count, latencies_us)
    })
}

unsafe extern "C" fn buf_sender_exact(
    state: i64,
    target: i64,
    len: i64,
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
        let fill_args = [len, 0x5Au8 as i64, 0];
        let mut buf_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_FILL_BYTES,
            fill_args.as_ptr() as usize as u64,
            &mut buf_ref,
        );
        if status != STATUS_OK {
            return status;
        }
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &buf_ref,
            count: 1,
        };
        (*context).roots = &frame;
        let send_arg = buf_ref as i64;
        let req = EffectRequest {
            operation: EFFECT_SEND_ACTOR,
            target,
            handler: wings_abi::encode_actor_handler(0, 0).unwrap(),
            arguments: &send_arg,
            count: 1,
            context_count: 0,
            list_mask: 0,
            bytes_mask: 1,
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
            reply: len,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn buf_sender_slack(
    state: i64,
    target: i64,
    doublings: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    static SEED: [u8; 4096] = [b'x'; 4096];
    // SAFETY: Runtime passes a valid mutable `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let lit_args = [SEED.as_ptr() as usize as i64, SEED.len() as i64, 0];
        let mut acc = 0u64;
        let status = heap_call(
            context,
            HEAP_STRING_LITERAL,
            lit_args.as_ptr() as usize as u64,
            &mut acc,
        );
        if status != STATUS_OK {
            return status;
        }
        let mut chunk = 0u64;
        let status = heap_call(
            context,
            HEAP_STRING_LITERAL,
            lit_args.as_ptr() as usize as u64,
            &mut chunk,
        );
        if status != STATUS_OK {
            return status;
        }
        // Repeated in-place concat triggers Vec growth slack on `acc`, then
        // sending `acc` exercises the peak-reserved chunked copy path
        // (`ShareBufferState::NeedsChunkedCopy`) for a ~4 MiB buffer.
        for _ in 0..doublings {
            let roots = [acc, chunk];
            let frame = ShadowFrame {
                previous: (*context).roots,
                slots: roots.as_ptr(),
                count: 2,
            };
            (*context).roots = &frame;
            let concat_args = [acc as i64, chunk as i64, 0];
            let mut next = 0u64;
            let status = heap_call(
                context,
                wings_abi::HEAP_CONCAT_STRINGS | HEAP_OP_INPLACE_FLAG,
                concat_args.as_ptr() as usize as u64,
                &mut next,
            );
            (*context).roots = frame.previous;
            if status != STATUS_OK {
                return status;
            }
            acc = next;
        }
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &acc,
            count: 1,
        };
        (*context).roots = &frame;
        let send_arg = acc as i64;
        let req = EffectRequest {
            operation: EFFECT_SEND_ACTOR,
            target,
            handler: wings_abi::encode_actor_handler(0, 1).unwrap(),
            arguments: &send_arg,
            count: 1,
            context_count: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 1,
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
            reply: (doublings + 1) * 4096,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn buf_receiver_bytes(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` and imported `bytes` ref in `a0`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let len_args = [a0, 0, 0];
        let mut len = 0u64;
        let status = heap_call(
            context,
            wings_abi::HEAP_BYTES_LEN,
            len_args.as_ptr() as usize as u64,
            &mut len,
        );
        if status != STATUS_OK {
            return status;
        }
        let first_args = [a0, 0, 0];
        let mut first = 0u64;
        let status = heap_call(
            context,
            wings_abi::HEAP_BYTE_AT,
            first_args.as_ptr() as usize as u64,
            &mut first,
        );
        if status != STATUS_OK {
            return status;
        }
        let last_args = [a0, len.saturating_sub(1) as i64, 0];
        let mut last = 0u64;
        let status = heap_call(
            context,
            wings_abi::HEAP_BYTE_AT,
            last_args.as_ptr() as usize as u64,
            &mut last,
        );
        if status != STATUS_OK {
            return status;
        }
        let ok = if first == 0x5A && last == 0x5A {
            len as i64
        } else {
            -1
        };
        (*context).output = ScalarOutput {
            state: ok,
            reply: 0,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn buf_receiver_str(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` and imported `str` ref in `a0`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let len_args = [a0, 0, 0];
        let mut len = 0u64;
        let status = heap_call(
            context,
            wings_abi::HEAP_STRING_LEN,
            len_args.as_ptr() as usize as u64,
            &mut len,
        );
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: len as i64,
            reply: 0,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn buf_receiver_get(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext`.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        };
    }
    STATUS_OK
}

fn buffer_pair_modules() -> (ScalarModule, ScalarModule) {
    let mut sender = module();
    let data = Arc::get_mut(&mut sender.inner).unwrap();
    data.manifest.process = "BufSender".into();
    data.manifest.handlers = vec![
        Handler {
            public: true,
            source_line: None,
            name: "SendExact".into(),
            kind: HandlerKind::Request,
            parameters: vec![
                ("target".into(), ValueType::Pid),
                ("len".into(), ValueType::Int),
            ],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "SendSlack".into(),
            kind: HandlerKind::Request,
            parameters: vec![
                ("target".into(), ValueType::Pid),
                ("steps".into(), ValueType::Int),
            ],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
    ];
    data.entries = vec![
        buf_sender_exact as ScalarEntry,
        buf_sender_slack as ScalarEntry,
    ]
    .into_boxed_slice();
    data.manifest.validate().unwrap();

    let mut receiver = module();
    let rdata = Arc::get_mut(&mut receiver.inner).unwrap();
    rdata.manifest.process = "BufReceiver".into();
    rdata.manifest.handlers = vec![
        Handler {
            public: true,
            source_line: None,
            name: "RecvBytes".into(),
            kind: HandlerKind::Message,
            parameters: vec![("data".into(), ValueType::BytesRef)],
            reply: None,
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "RecvStr".into(),
            kind: HandlerKind::Message,
            parameters: vec![("data".into(), ValueType::StringRef)],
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
        buf_receiver_bytes as ScalarEntry,
        buf_receiver_str as ScalarEntry,
        buf_receiver_get as ScalarEntry,
    ]
    .into_boxed_slice();
    rdata.manifest.validate().unwrap();
    (sender, receiver)
}

#[test]
fn single_worker_heartbeat_advances_during_4mib_buffer_share_and_copy() {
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
    let (sender_mod, recv_mod) = buffer_pair_modules();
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
        .spawn_with_heap(&sender_mod, actor_limits, 16)
        .unwrap();
    let recv_pid = handle.spawn_with_heap(&recv_mod, actor_limits, 16).unwrap();

    let ping = hb_mod.handler("Ping").unwrap();
    let send_exact = sender_mod.handler("SendExact").unwrap();
    let send_slack = sender_mod.handler("SendSlack").unwrap();
    let recv_get = recv_mod.handler("Get").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let hb_thread = run_heartbeat_loop(handle.clone(), hb_pid, ping.clone(), stop.clone());

    // 1. Exact-capacity 4 MiB buffer fill + first share.
    let mut req1 = handle
        .request_values(
            sender_pid,
            &send_exact,
            &[
                MessageValue::Pid(recv_pid.encode_capability()),
                MessageValue::Int(MAX_BYTES as i64),
            ],
            1_000_000,
            Duration::from_secs(10),
        )
        .unwrap();
    assert_eq!(
        req1.wait(Duration::from_secs(10)).unwrap(),
        Some(RequestOutcome::Reply(MAX_BYTES as i64))
    );
    drop(req1);

    // Confirm receiver observed all 4 MiB intact.
    let mut check1 = handle
        .request(recv_pid, &recv_get, &[], 1_000, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        check1.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(MAX_BYTES as i64))
    );
    drop(check1);

    // 2. Slack-bearing ~4 MiB string (512 * 4 KiB = 2 MiB + extra growth slack, or 1000 * 4 KiB = 4,000 KiB < 4 MiB)
    //    exercising `NeedsChunkedCopy` (peak-reserved 8 KiB chunked copy).
    let steps = 1000i64; // (1000 + 1) * 4096 = 4,100,096 bytes (~3.91 MiB) with Vec growth slack!
    let expected_str_len = (steps + 1) * 4096;
    let mut req2 = handle
        .request_values(
            sender_pid,
            &send_slack,
            &[
                MessageValue::Pid(recv_pid.encode_capability()),
                MessageValue::Int(steps),
            ],
            5_000_000,
            Duration::from_secs(15),
        )
        .unwrap();
    assert_eq!(
        req2.wait(Duration::from_secs(15)).unwrap(),
        Some(RequestOutcome::Reply(expected_str_len))
    );
    drop(req2);

    let mut check2 = handle
        .request(recv_pid, &recv_get, &[], 1_000, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        check2.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(expected_str_len))
    );
    drop(check2);

    stop.store(true, Ordering::Release);
    let (hb_count, mut hb_latencies) = hb_thread.join().unwrap();
    let hb_p99 = p99_micros(&mut hb_latencies);
    assert!(
        hb_count >= 5,
        "heartbeat should advance across 4 MiB buffer chunks (count={hb_count}, p99={hb_p99}us)"
    );
    assert!(
        hb_p99 < 250_000,
        "heartbeat p99 must stay bounded during 4 MiB chunked sharing (p99={hb_p99}us)"
    );

    handle.stop(sender_pid).unwrap();
    handle.stop(recv_pid).unwrap();
    handle.stop(hb_pid).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((
        ping, send_exact, send_slack, recv_get, hb_mod, sender_mod, recv_mod, handle, scheduler,
        tenant,
    ));
    assert_eq!(runtime.used(), Resources::default());
}

unsafe extern "C" fn map_heavy_init(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut map = 0u64;
        let status = heap_call(context, HEAP_MAP_EMPTY, 0, &mut map);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: map as i64,
            reply: 0,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn map_heavy_build(
    state: i64,
    count: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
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
            let args = [map as i64, k, k * 3 + 1];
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
        let _ = state;
        let mut len = 0u64;
        let status = heap_call(context, HEAP_MAP_LEN, map, &mut len);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: map as i64,
            reply: len as i64,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn map_heavy_clear(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut empty = 0u64;
        let status = heap_call(context, HEAP_MAP_EMPTY, 0, &mut empty);
        if status != STATUS_OK {
            return status;
        }
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &empty,
            count: 1,
        };
        (*context).roots = &frame;
        let mut ignored = 0u64;
        let status = heap_call(context, wings_abi::HEAP_COLLECT, 0, &mut ignored);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: empty as i64,
            reply: 0,
        };
        STATUS_OK
    }
}

fn map_heavy_module() -> ScalarModule {
    let mut m = module();
    let data = Arc::get_mut(&mut m.inner).unwrap();
    data.manifest.process = "HeavyMap".into();
    data.manifest.state = ValueType::MapRef(0);
    data.manifest.schemas = wings_abi::TypeSchemas {
        records: Vec::new(),
        lists: Vec::new(),
        maps: vec![MapSchema {
            key: ValueType::Int,
            value: ValueType::Int,
        }],
    };
    data.manifest.handlers = vec![
        Handler {
            public: true,
            source_line: None,
            name: "Build".into(),
            kind: HandlerKind::Request,
            parameters: vec![("count".into(), ValueType::Int)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "Clear".into(),
            kind: HandlerKind::Request,
            parameters: Vec::new(),
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
    ];
    data.initializer = map_heavy_init;
    data.entries = vec![
        map_heavy_build as ScalarEntry,
        map_heavy_clear as ScalarEntry,
    ]
    .into_boxed_slice();
    data.direct_entries = vec![None, None].into_boxed_slice();
    data.manifest.validate().unwrap();
    m
}

#[test]
fn single_worker_heartbeat_advances_during_65536_map_build_reclaim_and_drop() {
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
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let hb_mod = heartbeat_module();
    let heavy_mod = map_heavy_module();
    let actor_limits = Resources {
        bytes: 32 << 20,
        processes: 1,
        messages: 16,
        requests: 16,
    };
    let hb_pid = handle.spawn(&hb_mod, actor_limits).unwrap();
    let heavy_pid = handle
        .spawn_with_heap(&heavy_mod, actor_limits, 128)
        .unwrap();

    let ping = hb_mod.handler("Ping").unwrap();
    let build = heavy_mod.handler("Build").unwrap();
    let clear = heavy_mod.handler("Clear").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let hb_thread = run_heartbeat_loop(handle.clone(), hb_pid, ping.clone(), stop.clone());

    // 1. Build a full 65,536-entry local map<int, int>.
    let mut req = handle
        .request(
            heavy_pid,
            &build,
            &[65_536],
            5_000_000,
            Duration::from_secs(20),
        )
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(20)).unwrap(),
        Some(RequestOutcome::Reply(65_536))
    );
    drop(req);

    // 2. Replace with an empty map (unrooting the 65,536-entry map on commit)
    //    and collect on the next turn to exercise deferred HAMT cleanup in GC.
    for _ in 0..2 {
        let mut req = handle
            .request(heavy_pid, &clear, &[], 5_000_000, Duration::from_secs(10))
            .unwrap();
        assert_eq!(
            req.wait(Duration::from_secs(10)).unwrap(),
            Some(RequestOutcome::Reply(0))
        );
        drop(req);
    }

    // 3. Rebuild 65,536 entries and stop the actor so `RecordHeap::drop` offloads
    //    the HAMT frontier to `HamtReaper` on the single worker while heartbeat runs.
    let mut req = handle
        .request(
            heavy_pid,
            &build,
            &[65_536],
            5_000_000,
            Duration::from_secs(20),
        )
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(20)).unwrap(),
        Some(RequestOutcome::Reply(65_536))
    );
    drop(req);

    handle.stop(heavy_pid).unwrap();
    // Keep heartbeat running briefly while `HamtReaper` drains the retired 65,536-entry map.
    let wait_reap = Instant::now() + Duration::from_secs(5);
    while handle.has_pending_hamt_cleanup() && Instant::now() < wait_reap {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        !handle.has_pending_hamt_cleanup(),
        "single worker should finish draining queued HAMT cleanup while heartbeat is active"
    );

    stop.store(true, Ordering::Release);
    let (hb_count, mut hb_latencies) = hb_thread.join().unwrap();
    let hb_p99 = p99_micros(&mut hb_latencies);
    assert!(
        hb_count >= 10,
        "heartbeat should advance across 65,536-entry map build, GC, and reaper drop (count={hb_count}, p99={hb_p99}us)"
    );
    assert!(
        hb_p99 < 250_000,
        "heartbeat p99 must stay bounded during 65,536-entry map lifecycle (p99={hb_p99}us)"
    );

    handle.stop(hb_pid).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    drop((
        ping, build, clear, hb_mod, heavy_mod, handle, scheduler, tenant,
    ));
    assert_eq!(runtime.used(), Resources::default());
}

mod typed_and_reclaim;
