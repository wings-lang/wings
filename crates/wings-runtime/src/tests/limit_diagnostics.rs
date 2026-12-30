//! P0-2 acceptance tests: structured capacity diagnostics across
//! `local_construct`, `send`, `receive`, and `host_io` stages, distinguishing
//! `heap_slots` exhaustion from `Process -> Tenant -> Runtime` byte admission,
//! verifying the exact `1 + 2 * N` map node boundary (511/512 -> 1025), and
//! proving `--message-nodes` leaves the 64 KiB hostcall cap unchanged.

use std::time::Duration;

use wings_abi::{
    EFFECT_ASYNC_HOSTCALL, EFFECT_HOSTCALL, EFFECT_SEND_ACTOR, EffectRequest, HEAP_FILL_BYTES,
    HEAP_MAP_EMPTY, HEAP_MAP_GET, HEAP_MAP_LEN, HEAP_MAP_SET, HEAP_OP_INPLACE_FLAG,
    HEAP_PREPEND_INT, HandlerKind, MapSchema, STATUS_INVALID_CONTROL, STATUS_OK, ScalarContext,
    ScalarEntry, ScalarOutput, ShadowFrame, ValueType,
};
use wings_artifact::Handler;

use super::*;
use crate::heap::MAX_BYTES;
use crate::message_values::MessageTransferBudget;

unsafe extern "C" fn build_and_send_map(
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
            let frame = ShadowFrame {
                previous: (*context).roots,
                slots: &map,
                count: 1,
            };
            (*context).roots = &frame;
            let args = [map as i64, k, k * 11 + 5];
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

unsafe extern "C" fn send_hostcall_payload(
    state: i64,
    payload_len: i64,
    is_async: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    static CAP_NAME: &[u8] = b"log.info";
    // SAFETY: Runtime passes a valid mutable `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let name_args = [CAP_NAME.as_ptr() as usize as i64, CAP_NAME.len() as i64, 0];
        let mut name_ref = 0u64;
        let status = heap_call(
            context,
            wings_abi::HEAP_STRING_LITERAL,
            name_args.as_ptr() as usize as u64,
            &mut name_ref,
        );
        if status != STATUS_OK {
            return status;
        }
        let frame1 = ShadowFrame {
            previous: (*context).roots,
            slots: &name_ref,
            count: 1,
        };
        (*context).roots = &frame1;
        let fill_args = [payload_len, b'z' as i64, 0];
        let mut body_ref = 0u64;
        let status = heap_call(
            context,
            HEAP_FILL_BYTES,
            fill_args.as_ptr() as usize as u64,
            &mut body_ref,
        );
        (*context).roots = frame1.previous;
        if status != STATUS_OK {
            return status;
        }
        let roots = [name_ref, body_ref];
        let frame2 = ShadowFrame {
            previous: (*context).roots,
            slots: roots.as_ptr(),
            count: 2,
        };
        (*context).roots = &frame2;
        let args = [name_ref as i64, body_ref as i64];
        let req = EffectRequest {
            operation: if is_async != 0 {
                EFFECT_ASYNC_HOSTCALL
            } else {
                EFFECT_HOSTCALL
            },
            target: 0,
            handler: 0,
            arguments: args.as_ptr(),
            count: 2,
            context_count: 0,
            list_mask: 0,
            bytes_mask: 0b10,
            string_mask: 0b01,
            callback: 0,
            timeout_ms: 1_000,
        };
        let mut out = 0i64;
        let status = effect_call(context, &req, &mut out);
        (*context).roots = frame2.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: state + 1,
            reply: out,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn recv_and_verify_map(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` and imported map ref in `a0`.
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
            if val as i64 != k * 11 + 5 {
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

unsafe extern "C" fn recv_bytes_noop(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` and imported bytes ref in `a0`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let args = [a0, 0, 0];
        let mut len = 0u64;
        let status = heap_call(
            context,
            wings_abi::HEAP_BYTES_LEN,
            args.as_ptr() as usize as u64,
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

unsafe extern "C" fn return_state(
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

fn map_and_hostcall_modules() -> (ScalarModule, ScalarModule) {
    let schemas = wings_abi::TypeSchemas {
        records: Vec::new(),
        lists: Vec::new(),
        maps: vec![MapSchema {
            key: ValueType::Int,
            value: ValueType::Int,
        }],
    };
    let mut recv = module();
    let rdata = Arc::get_mut(&mut recv.inner).unwrap();
    rdata.manifest.process = "DiagReceiver".into();
    rdata.manifest.schemas = schemas.clone();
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
            name: "RecvBytes".into(),
            kind: HandlerKind::Message,
            parameters: vec![("b".into(), ValueType::BytesRef)],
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
        recv_and_verify_map as ScalarEntry,
        recv_bytes_noop as ScalarEntry,
        return_state as ScalarEntry,
    ]
    .into_boxed_slice();
    rdata.manifest.validate().unwrap();

    let mut send = module();
    let sdata = Arc::get_mut(&mut send.inner).unwrap();
    sdata.manifest.process = "DiagSender".into();
    sdata.manifest.schemas = schemas;
    sdata.manifest.handlers = vec![
        Handler {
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
        },
        Handler {
            public: true,
            source_line: None,
            name: "SendHostcall".into(),
            kind: HandlerKind::Request,
            parameters: vec![
                ("len".into(), ValueType::Int),
                ("is_async".into(), ValueType::Int),
            ],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
    ];
    sdata.entries = vec![
        build_and_send_map as ScalarEntry,
        send_hostcall_payload as ScalarEntry,
    ]
    .into_boxed_slice();
    sdata.manifest.validate().unwrap();
    (recv, send)
}

#[test]
fn map_511_passes_512_reports_1025_nodes_and_1025_budget_keeps_hostcall_at_64k() {
    let total = Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 64,
    };
    let actor_quota = Resources {
        bytes: 16 << 20,
        processes: 1,
        messages: 16,
        requests: 16,
    };

    // Part A: Default budget (1,024 nodes / 64 KiB):
    // 511 entries -> 1 + 2 * 511 = 1,023 nodes (passes);
    // 512 entries -> 1 + 2 * 512 = 1,025 nodes (fails with explicit diagnostic).
    {
        let runtime = ResourceAccount::runtime(total);
        let tenant = runtime.tenant_accounted(total).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 16,
                requests: 32,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let (recv_mod, send_mod) = map_and_hostcall_modules();
        handle
            .register_modules(&[recv_mod.clone(), send_mod.clone()])
            .unwrap();
        let recv_pid = handle.spawn_with_heap(&recv_mod, actor_quota, 64).unwrap();
        let send_pid = handle.spawn_with_heap(&send_mod, actor_quota, 64).unwrap();
        let send_map = send_mod.handler("SendMap").unwrap();
        let recv_get = recv_mod.handler("Get").unwrap();

        let mut ok_req = handle
            .request_values(
                send_pid,
                &send_map,
                &[
                    MessageValue::Pid(recv_pid.encode_capability()),
                    MessageValue::Int(511),
                ],
                500_000,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            ok_req.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(511))
        );
        drop(ok_req);

        let mut check = handle
            .request(recv_pid, &recv_get, &[], 500_000, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            check.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(511))
        );
        drop(check);

        // 512 entries -> needs 1,025 nodes > 1,024 default limit.
        let mut fail_req = handle
            .request_values(
                send_pid,
                &send_map,
                &[
                    MessageValue::Pid(recv_pid.encode_capability()),
                    MessageValue::Int(512),
                ],
                500_000,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            fail_req.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Failed)
        );
        drop(fail_req);

        let faults = handle.recent_faults();
        let fault = faults
            .last()
            .expect("512-entry map failure must record a fault report");
        assert!(
            fault.reason.contains("export_map")
                && fault.reason.contains("send stage")
                && fault.reason.contains("message_nodes")
                && fault.reason.contains("requested 1025")
                && fault.reason.contains("limit 1024"),
            "unexpected 512-entry diagnostic: {}",
            fault.reason
        );

        drop((
            send_map, recv_get, recv_mod, send_mod, handle, scheduler, tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }

    // Part B: Raise node budget to 1,025 (`--message-nodes 1025`), leaving
    // byte budget at default 64 KiB:
    // - 512 entries succeed and receiver reads all 512 entries;
    // - sync & async hostcalls with 65,537 bytes still fail at `host_io` stage
    //   citing `hostcall_payload_bytes (requested 65537, limit 65536)`.
    {
        let runtime = ResourceAccount::runtime(total);
        let tenant = runtime.tenant_accounted(total).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 16,
                requests: 32,
                transfer_budget: MessageTransferBudget {
                    max_nodes: 1_025,
                    ..MessageTransferBudget::default()
                },
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let (recv_mod, send_mod) = map_and_hostcall_modules();
        handle
            .register_modules(&[recv_mod.clone(), send_mod.clone()])
            .unwrap();
        let recv_pid = handle.spawn_with_heap(&recv_mod, actor_quota, 64).unwrap();
        let send_pid = handle.spawn_with_heap(&send_mod, actor_quota, 64).unwrap();
        let send_map = send_mod.handler("SendMap").unwrap();
        let send_hostcall = send_mod.handler("SendHostcall").unwrap();
        let recv_get = recv_mod.handler("Get").unwrap();

        let mut ok_req = handle
            .request_values(
                send_pid,
                &send_map,
                &[
                    MessageValue::Pid(recv_pid.encode_capability()),
                    MessageValue::Int(512),
                ],
                500_000,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            ok_req.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(512))
        );
        drop(ok_req);

        let mut check = handle
            .request(recv_pid, &recv_get, &[], 500_000, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            check.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(512))
        );
        drop(check);

        // Both sync and async hostcalls remain capped at 64 KiB (65,536 bytes).
        // Combined buffer payload = 8 ("log.info") + 65,529 = 65,537 bytes > 65,536.
        let body_len = (MAX_HOSTCALL_PAYLOAD_BYTES - "log.info".len() + 1) as i64;
        for is_async in [0i64, 1] {
            let probe = handle.spawn_with_heap(&send_mod, actor_quota, 64).unwrap();
            let mut req = handle
                .request(
                    probe,
                    &send_hostcall,
                    &[body_len, is_async],
                    500_000,
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(
                req.wait(Duration::from_secs(5)).unwrap(),
                Some(RequestOutcome::Failed)
            );
            drop(req);

            let faults = handle.recent_faults();
            let fault = faults
                .last()
                .expect("oversized hostcall must record a fault report");
            assert!(
                fault.reason.contains("hostcall_payload")
                    && fault.reason.contains("host_io stage")
                    && fault.reason.contains("hostcall_payload_bytes")
                    && fault.reason.contains("requested 65537")
                    && fault.reason.contains("limit 65536"),
                "unexpected hostcall diagnostic (async={is_async}): {}",
                fault.reason
            );
        }

        drop((
            send_map,
            send_hostcall,
            recv_get,
            recv_mod,
            send_mod,
            handle,
            scheduler,
            tenant,
        ));
        assert_eq!(runtime.used(), Resources::default());
    }
}

unsafe extern "C" fn alloc_many_list_nodes(
    _state: i64,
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
        let mut acc = 0u64;
        let status = heap_call(context, wings_abi::HEAP_EMPTY_INTS, 0, &mut acc);
        if status != STATUS_OK {
            return status;
        }
        for i in 0..count {
            let frame = ShadowFrame {
                previous: (*context).roots,
                slots: &acc,
                count: 1,
            };
            (*context).roots = &frame;
            let mut next = acc;
            let status = heap_call(context, HEAP_PREPEND_INT, i as u64, &mut next);
            (*context).roots = frame.previous;
            if status != STATUS_OK {
                return status;
            }
            acc = next;
        }
        (*context).output = ScalarOutput {
            state: count,
            reply: count,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn fill_local_bytes(
    _state: i64,
    len: i64,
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
        let args = [len, 7, 0];
        let mut out = 0u64;
        let status = heap_call(
            context,
            HEAP_FILL_BYTES,
            args.as_ptr() as usize as u64,
            &mut out,
        );
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: len,
            reply: len,
        };
        STATUS_OK
    }
}

fn local_diag_module() -> ScalarModule {
    let mut m = module();
    let data = Arc::get_mut(&mut m.inner).unwrap();
    data.manifest.process = "LocalDiag".into();
    data.manifest.handlers = vec![
        Handler {
            public: true,
            source_line: None,
            name: "AllocNodes".into(),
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
            name: "FillBytes".into(),
            kind: HandlerKind::Request,
            parameters: vec![("len".into(), ValueType::Int)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        },
    ];
    data.entries = vec![
        alloc_many_list_nodes as ScalarEntry,
        fill_local_bytes as ScalarEntry,
    ]
    .into_boxed_slice();
    data.manifest.validate().unwrap();
    m
}

#[test]
fn diagnostics_distinguish_heap_slots_value_bytes_and_three_level_byte_admission() {
    let m = local_diag_module();
    let cancel = CancellationToken::default();

    // 1. Heap slot exhaustion (`heap_slots`) vs byte admission: generous bytes, 4 slots.
    {
        let runtime = ResourceAccount::runtime(limits(16 << 20));
        let tenant = runtime.tenant(limits(16 << 20)).unwrap();
        let process = tenant.process(limits(16 << 20)).unwrap();
        let pool = StackPool::new_accounted(&tenant, 1, 0)
            .unwrap()
            .for_process(&process)
            .unwrap();
        let mut proc = m.instantiate_with_heap(&pool, &process, 4).unwrap();
        let err = proc
            .invoke_controlled("AllocNodes", &[5], 10_000, &cancel)
            .unwrap_err();
        assert!(
            err.contains("local_construct stage")
                && err.contains("heap_slots")
                && err.contains("used 4")
                && err.contains("limit 4"),
            "expected heap_slots diagnostic, got: {err}"
        );
        drop((proc, pool, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    // 2. Single-value cap (`value_bytes`): 4 MiB + 1 fails before allocation.
    {
        let runtime = ResourceAccount::runtime(limits(16 << 20));
        let tenant = runtime.tenant(limits(16 << 20)).unwrap();
        let process = tenant.process(limits(16 << 20)).unwrap();
        let pool = StackPool::new_accounted(&tenant, 1, 0)
            .unwrap()
            .for_process(&process)
            .unwrap();
        let mut proc = m.instantiate_with_heap(&pool, &process, 16).unwrap();
        let err = proc
            .invoke_controlled("FillBytes", &[(MAX_BYTES + 1) as i64], 100_000, &cancel)
            .unwrap_err();
        assert!(
            err.contains("fill_bytes")
                && err.contains("local_construct stage")
                && err.contains("value_bytes")
                && err.contains("requested 4194305")
                && err.contains("limit 4194304"),
            "expected value_bytes diagnostic, got: {err}"
        );
        drop((proc, pool, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    // 3. Process / Tenant / Runtime byte admission failure:
    //    - Process limit == 4 MiB trying to allocate a 4 MiB buffer fails at
    //      `process_bytes` (single-value cap != actor usable memory).
    //    - When Process has ample room but a sibling reservation leaves < 4 MiB
    //      on Tenant or Runtime, the diagnostic names `tenant_bytes` or `runtime_bytes`.
    for (target_level, expected_kind) in [
        (ResourceLevel::Process, "process_bytes"),
        (ResourceLevel::Tenant, "tenant_bytes"),
        (ResourceLevel::Runtime, "runtime_bytes"),
    ] {
        let total = 16 << 20;
        let runtime = ResourceAccount::runtime(limits(total));
        let tenant = runtime.tenant(limits(total)).unwrap();
        let pr_limit = if target_level == ResourceLevel::Process {
            MAX_BYTES as u64
        } else {
            total
        };
        let process = tenant.process(limits(pr_limit)).unwrap();
        let pool = StackPool::new_accounted(&tenant, 1, 0)
            .unwrap()
            .for_process(&process)
            .unwrap();
        let mut proc = m.instantiate_with_heap(&pool, &process, 16).unwrap();
        let blocker = match target_level {
            ResourceLevel::Process => None,
            ResourceLevel::Tenant => {
                let avail = tenant.limit().bytes - tenant.used().bytes;
                Some(
                    tenant
                        .reserve_bytes(avail - (MAX_BYTES as u64) + 1024)
                        .unwrap(),
                )
            }
            ResourceLevel::Runtime => {
                let other_tenant = runtime.tenant(limits(total)).unwrap();
                let avail = runtime.limit().bytes - runtime.used().bytes;
                let charge = other_tenant
                    .reserve_bytes(avail - (MAX_BYTES as u64) + 1024)
                    .unwrap();
                Some(charge)
            }
        };
        let err = proc
            .invoke_controlled("FillBytes", &[MAX_BYTES as i64], 100_000, &cancel)
            .unwrap_err();
        assert!(
            err.contains("local_construct stage")
                && err.contains(expected_kind)
                && err.contains("requested 4194304"),
            "expected {expected_kind} diagnostic for {target_level:?}, got: {err}"
        );
        drop((blocker, proc, pool, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    // 4. Receive-stage byte admission failure (`receive stage` + `process_bytes`).
    {
        let (recv_mod, _send_mod) = map_and_hostcall_modules();
        let total = Resources {
            bytes: 32 << 20,
            processes: 8,
            messages: 16,
            requests: 16,
        };
        let runtime = ResourceAccount::runtime(total);
        let tenant = runtime.tenant_accounted(total).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 8,
                requests: 16,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        // Tight process byte limit: enough for actor + coroutine stack (~256 KiB)
        // + 60 KiB incoming envelope (~318 KiB total), not enough to allocate a
        // second 60 KiB buffer while importing into the receiver's managed heap.
        let tight = Resources {
            bytes: 350 << 10,
            processes: 1,
            messages: 8,
            requests: 8,
        };
        let recv_pid = handle.spawn_with_heap(&recv_mod, tight, 16).unwrap();
        let recv_bytes = recv_mod.handler("RecvBytes").unwrap();
        let payload = vec![0xABu8; 60 << 10];
        handle
            .send_values(
                recv_pid,
                &recv_bytes,
                &[MessageValue::Bytes(&payload)],
                50_000,
            )
            .unwrap();
        assert!(handle.drain(Duration::from_secs(5)).drained);
        let faults = handle.recent_faults();
        let metrics = handle.metrics();
        let snap = handle.snapshot(recv_pid).ok();
        let fault = faults.last().unwrap_or_else(|| {
            panic!("receiver byte quota exhaustion must record a fault (metrics={metrics:?}, snap={snap:?})")
        });
        assert!(
            fault.reason.contains("receive stage") && fault.reason.contains("process_bytes"),
            "expected receive stage process_bytes diagnostic, got: {}",
            fault.reason
        );
        drop((recv_bytes, recv_mod, handle, scheduler, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
