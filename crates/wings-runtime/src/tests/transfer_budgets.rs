//! B1.3 cross-actor map transfer budget & admission verification:
//! - Default 1,024-node budget reproduces exact 511/512 `map<int, int>` boundary
//!   across `tell`, `ask`+reply, and parameterized `spawn`.
//! - Raised `MessageTransferBudget` round-trips 512 and 2,048 entries, enforces
//!   the new ceiling (rejecting 2,049), preserves budget across park/resume,
//!   and distinguishes sender submission from receiver full-value verification.
//! - Three-level resource admission governs export/import scratch buffers and
//!   rolls back cleanly on sender or receiver quota exhaustion.

use super::*;
use wings_abi::{
    EFFECT_REQUEST_ACTOR, EFFECT_SEND_ACTOR, EFFECT_SPAWN_ACTOR, EffectRequest, HEAP_MAP_EMPTY,
    HEAP_MAP_GET, HEAP_MAP_LEN, HEAP_MAP_SET, HandlerKind, ShadowFrame,
};

/// Builds a `map<int, int>` with keys `0..count` and values `k * 10 + 7`.
unsafe fn build_int_map(context: *mut ScalarContext, count: i64) -> Result<u64, u32> {
    // SAFETY: Caller passes the active handler's valid mutable `ScalarContext`.
    unsafe {
        let heap_call = (*context).heap_call.ok_or(STATUS_INVALID_CONTROL)?;
        let mut map = 0u64;
        let status = heap_call(context, HEAP_MAP_EMPTY, 0, &mut map);
        if status != STATUS_OK {
            return Err(status);
        }
        for k in 0..count {
            let frame = ShadowFrame {
                previous: (*context).roots,
                slots: &map,
                count: 1,
            };
            (*context).roots = &frame;
            let args = [map as i64, k, k * 10 + 7];
            let mut next = 0u64;
            let status = heap_call(
                context,
                HEAP_MAP_SET,
                args.as_ptr() as usize as u64,
                &mut next,
            );
            (*context).roots = frame.previous;
            if status != STATUS_OK {
                return Err(status);
            }
            map = next;
        }
        Ok(map)
    }
}

/// Verifies every entry `0..len` in `map` has value `k * 10 + 7`.
/// Returns `len` on exact match or `-1` on mismatch.
unsafe fn verify_int_map(context: *mut ScalarContext, map: u64) -> Result<i64, u32> {
    // SAFETY: Caller passes the active handler's valid mutable `ScalarContext`.
    unsafe {
        let heap_call = (*context).heap_call.ok_or(STATUS_INVALID_CONTROL)?;
        let mut len = 0u64;
        let status = heap_call(context, HEAP_MAP_LEN, map, &mut len);
        if status != STATUS_OK {
            return Err(status);
        }
        for k in 0..len as i64 {
            let args = [map as i64, k, 0];
            let mut val = 0u64;
            let status = heap_call(
                context,
                HEAP_MAP_GET,
                args.as_ptr() as usize as u64,
                &mut val,
            );
            if status != STATUS_OK {
                return Err(status);
            }
            if val as i64 != k * 10 + 7 {
                return Ok(-1);
            }
        }
        Ok(len as i64)
    }
}

unsafe extern "C" fn map_receiver_init(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Initializer receives incoming `map<int, int>` argument in `a0`.
    unsafe {
        match verify_int_map(context, a0 as u64) {
            Ok(verified_len) => {
                (*context).output = ScalarOutput {
                    state: verified_len,
                    reply: 0,
                };
                STATUS_OK
            }
            Err(status) => status,
        }
    }
}

unsafe extern "C" fn map_receiver_store(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Handler receives incoming `map<int, int>` in `a0` and validates all entries.
    unsafe {
        match verify_int_map(context, a0 as u64) {
            Ok(verified_len) => {
                (*context).output = ScalarOutput {
                    state: verified_len,
                    reply: 0,
                };
                STATUS_OK
            }
            Err(status) => status,
        }
    }
}

unsafe extern "C" fn map_receiver_echo(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Handler verifies incoming map and returns the exact same map ref.
    unsafe {
        match verify_int_map(context, a0 as u64) {
            Ok(verified_len) => {
                (*context).output = ScalarOutput {
                    state: verified_len,
                    reply: a0,
                };
                STATUS_OK
            }
            Err(status) => status,
        }
    }
}

pub(super) unsafe extern "C" fn read_verified_state(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime provides valid `ScalarContext`.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn map_sender_tell(
    state: i64,
    target_pid: i64,
    count: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Builds `count`-entry map and sends `Store` (actor 0, handler 0) to `target_pid`.
    unsafe {
        let map = match build_int_map(context, count) {
            Ok(m) => m,
            Err(s) => return s,
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &map,
            count: 1,
        };
        (*context).roots = &frame;
        let args = [map as i64];
        let request = EffectRequest {
            operation: EFFECT_SEND_ACTOR,
            target: target_pid,
            handler: wings_abi::encode_actor_handler(0, 0).unwrap(),
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut out = 0i64;
        let status = effect_call(context, &request, &mut out);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput { state, reply: 1 };
        STATUS_OK
    }
}

unsafe extern "C" fn map_sender_ask(
    state: i64,
    target_pid: i64,
    count: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Builds `count`-entry map and asks `Echo` (actor 0, handler 1) with callback 3.
    unsafe {
        let map = match build_int_map(context, count) {
            Ok(m) => m,
            Err(s) => return s,
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &map,
            count: 1,
        };
        (*context).roots = &frame;
        let args = [map as i64];
        let request = EffectRequest {
            operation: EFFECT_REQUEST_ACTOR,
            target: target_pid,
            handler: wings_abi::encode_actor_handler(0, 1).unwrap(),
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            callback: 3,
            timeout_ms: 5_000,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut req_id = 0i64;
        let status = effect_call(context, &request, &mut req_id);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: req_id,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn map_sender_spawn(
    state: i64,
    count: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Builds `count`-entry map and spawns actor 0 (`MapReceiver`) with it.
    unsafe {
        let map = match build_int_map(context, count) {
            Ok(m) => m,
            Err(s) => return s,
        };
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &map,
            count: 1,
        };
        (*context).roots = &frame;
        let args = [map as i64];
        let request = EffectRequest {
            operation: EFFECT_SPAWN_ACTOR,
            target: 0,
            handler: 0,
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut child_pid = 0i64;
        let status = effect_call(context, &request, &mut child_pid);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: child_pid,
        };
        STATUS_OK
    }
}

unsafe extern "C" fn map_sender_on_reply(
    _state: i64,
    _req: i64,
    reply_status: i64,
    map_arg: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Verifies echoed map on `ST_OK`, otherwise stores `-100 - reply_status`.
    unsafe {
        let verified = if reply_status == 0 {
            match verify_int_map(context, map_arg as u64) {
                Ok(n) => n,
                Err(s) => return s,
            }
        } else {
            -100 - reply_status
        };
        (*context).output = ScalarOutput {
            state: verified,
            reply: 0,
        };
        STATUS_OK
    }
}

fn map_schemas() -> wings_abi::TypeSchemas {
    wings_abi::TypeSchemas {
        maps: vec![wings_abi::MapSchema {
            key: ValueType::Int,
            value: ValueType::Int,
        }],
        ..wings_abi::TypeSchemas::default()
    }
}

fn req_handler(name: &str, parameters: Vec<(String, ValueType)>, reply: ValueType) -> Handler {
    Handler {
        public: true,
        source_line: None,
        name: name.into(),
        kind: HandlerKind::Request,
        parameters,
        reply: Some(reply),
        source_parameters: None,
        context: vec![],
        completion: None,
    }
}

fn map_receiver_module() -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "MapReceiver".into(),
        state: ValueType::Int,
        init_parameters: vec![("initial".into(), ValueType::MapRef(0))],
        init_source_parameters: None,
        handlers: vec![
            Handler {
                public: true,
                source_line: None,
                name: "Store".into(),
                kind: HandlerKind::Message,
                parameters: vec![("m".into(), ValueType::MapRef(0))],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            req_handler(
                "Echo",
                vec![("m".into(), ValueType::MapRef(0))],
                ValueType::MapRef(0),
            ),
            req_handler("Verified", vec![], ValueType::Int),
        ],
        schemas: map_schemas(),
        uses_heap: true,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: map_receiver_init,
            entries: vec![
                map_receiver_store as ScalarEntry,
                map_receiver_echo as ScalarEntry,
                read_verified_state as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

fn map_sender_module() -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "MapSender".into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![
            req_handler(
                "TellMap",
                vec![
                    ("target".into(), ValueType::Pid),
                    ("count".into(), ValueType::Int),
                ],
                ValueType::Int,
            ),
            req_handler(
                "AskMap",
                vec![
                    ("target".into(), ValueType::Pid),
                    ("count".into(), ValueType::Int),
                ],
                ValueType::Int,
            ),
            req_handler(
                "SpawnMap",
                vec![("count".into(), ValueType::Int)],
                ValueType::Pid,
            ),
            Handler {
                public: false,
                source_line: None,
                name: "OnEcho".into(),
                kind: HandlerKind::Reply,
                parameters: vec![
                    ("req".into(), ValueType::RequestId),
                    ("status".into(), ValueType::Int),
                    ("value".into(), ValueType::MapRef(0)),
                ],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: Some(ValueType::MapRef(0)),
            },
            req_handler("Verified", vec![], ValueType::Int),
        ],
        schemas: map_schemas(),
        uses_heap: true,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: initialize,
            entries: vec![
                map_sender_tell as ScalarEntry,
                map_sender_ask as ScalarEntry,
                map_sender_spawn as ScalarEntry,
                map_sender_on_reply as ScalarEntry,
                read_verified_state as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

pub(super) fn wait_for_verified(
    handle: &SchedulerHandle,
    pid: SchedulerPid,
    verified_h: &HandlerId,
    expected: i64,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut ticket = handle
            .request(pid, verified_h, &[], 1_000_000, Duration::from_secs(2))
            .unwrap();
        let outcome = ticket.wait(Duration::from_secs(2)).unwrap().unwrap();
        drop(ticket);
        if outcome == RequestOutcome::Reply(expected) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for verified={expected}, last={outcome:?}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn default_budget_enforces_511_512_map_boundary_across_tell_ask_reply_and_spawn() {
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
            workers: 1,
            capacity: 16,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let receiver_mod = map_receiver_module();
    let sender_mod = map_sender_module();
    handle
        .register_modules(&[receiver_mod.clone(), sender_mod.clone()])
        .unwrap();
    handle
        .set_actor_policy(
            &receiver_mod,
            ActorSpawnPolicy {
                heap_records: Some(1024),
                limits: Some(Resources {
                    bytes: 32 << 20,
                    processes: 1,
                    messages: 64,
                    requests: 32,
                }),
                outbound_tcp_policy: None,
            },
        )
        .unwrap();

    let tell_h = sender_mod.handler("TellMap").unwrap();
    let ask_h = sender_mod.handler("AskMap").unwrap();
    let spawn_h = sender_mod.handler("SpawnMap").unwrap();
    let sender_verified_h = sender_mod.handler("Verified").unwrap();
    let recv_verified_h = receiver_mod.handler("Verified").unwrap();

    let sender = handle.spawn_with_heap(&sender_mod, quota, 1024).unwrap();
    let mut t = handle
        .request(sender, &spawn_h, &[511], 2_000_000, Duration::from_secs(5))
        .unwrap();
    let RequestOutcome::Reply(recv_cap) = t.wait(Duration::from_secs(5)).unwrap().unwrap() else {
        panic!("expected 511-entry spawn to succeed");
    };
    drop(t);
    let receiver = sender.decode_peer(recv_cap).unwrap();
    wait_for_verified(&handle, receiver, &recv_verified_h, 511);

    let mut t = handle
        .request_values(
            sender,
            &tell_h,
            &[MessageValue::Pid(recv_cap), MessageValue::Int(511)],
            2_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(1))
    );
    drop(t);
    wait_for_verified(&handle, receiver, &recv_verified_h, 511);

    let mut t = handle
        .request_values(
            sender,
            &ask_h,
            &[MessageValue::Pid(recv_cap), MessageValue::Int(511)],
            2_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(matches!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(req_id)) if req_id > 0
    ));
    drop(t);
    wait_for_verified(&handle, sender, &sender_verified_h, 511);

    for (handler, args) in [
        (
            &tell_h,
            vec![MessageValue::Pid(recv_cap), MessageValue::Int(512)],
        ),
        (
            &ask_h,
            vec![MessageValue::Pid(recv_cap), MessageValue::Int(512)],
        ),
        (&spawn_h, vec![MessageValue::Int(512)]),
    ] {
        let probe = handle.spawn_with_heap(&sender_mod, quota, 1024).unwrap();
        let mut t = handle
            .request_values(probe, handler, &args, 2_000_000, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            t.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Failed),
            "512-entry {} must be rejected under default 1024-node budget",
            handler.schema().name
        );
        drop(t);
    }
    wait_for_verified(&handle, receiver, &recv_verified_h, 511);

    drop((handle, scheduler, receiver_mod, sender_mod, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn raised_budget_roundtrips_512_and_2048_entry_maps_and_rejects_2049_and_survives_park() {
    let budget = MessageTransferBudget::new(4097, 2 << 20).unwrap();
    assert!(MessageTransferBudget::new(0, 65536).is_err());
    assert!(MessageTransferBudget::new(MAX_MESSAGE_NODES_LIMIT + 1, 65536).is_err());
    assert!(MessageTransferBudget::new(1024, 0).is_err());
    assert!(MessageTransferBudget::new(1024, MAX_MESSAGE_BYTES_LIMIT + 1).is_err());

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
            workers: 2,
            capacity: 16,
            requests: 16,
            transfer_budget: budget,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let receiver_mod = map_receiver_module();
    let sender_mod = map_sender_module();
    handle
        .register_modules(&[receiver_mod.clone(), sender_mod.clone()])
        .unwrap();
    handle
        .set_actor_policy(
            &receiver_mod,
            ActorSpawnPolicy {
                heap_records: Some(1024),
                limits: Some(Resources {
                    bytes: 64 << 20,
                    processes: 1,
                    messages: 64,
                    requests: 32,
                }),
                outbound_tcp_policy: None,
            },
        )
        .unwrap();

    let tell_h = sender_mod.handler("TellMap").unwrap();
    let ask_h = sender_mod.handler("AskMap").unwrap();
    let spawn_h = sender_mod.handler("SpawnMap").unwrap();
    let sender_verified_h = sender_mod.handler("Verified").unwrap();
    let recv_verified_h = receiver_mod.handler("Verified").unwrap();

    let sender = handle.spawn_with_heap(&sender_mod, quota, 1024).unwrap();
    for count in [512i64, 2048] {
        let mut t = handle
            .request(
                sender,
                &spawn_h,
                &[count],
                10_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        let RequestOutcome::Reply(recv_cap) = t.wait(Duration::from_secs(5)).unwrap().unwrap()
        else {
            panic!("expected {count}-entry spawn to succeed under 4097-node budget");
        };
        drop(t);
        let receiver = sender.decode_peer(recv_cap).unwrap();
        wait_for_verified(&handle, receiver, &recv_verified_h, count);

        let _ = handle.trim_idle(sender);
        let _ = handle.trim_idle(receiver);

        let mut t = handle
            .request_values(
                sender,
                &tell_h,
                &[MessageValue::Pid(recv_cap), MessageValue::Int(count)],
                10_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(
            t.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(1))
        );
        drop(t);
        wait_for_verified(&handle, receiver, &recv_verified_h, count);

        let mut t = handle
            .request_values(
                sender,
                &ask_h,
                &[MessageValue::Pid(recv_cap), MessageValue::Int(count)],
                10_000_000,
                Duration::from_secs(5),
            )
            .unwrap();
        assert!(matches!(
            t.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(req_id)) if req_id > 0
        ));
        drop(t);
        wait_for_verified(&handle, sender, &sender_verified_h, count);
    }

    let mut t = handle
        .request(sender, &spawn_h, &[512], 5_000_000, Duration::from_secs(5))
        .unwrap();
    let RequestOutcome::Reply(recv_cap) = t.wait(Duration::from_secs(5)).unwrap().unwrap() else {
        panic!("expected 512-entry spawn");
    };
    drop(t);
    for (handler, args) in [
        (
            &tell_h,
            vec![MessageValue::Pid(recv_cap), MessageValue::Int(2049)],
        ),
        (
            &ask_h,
            vec![MessageValue::Pid(recv_cap), MessageValue::Int(2049)],
        ),
        (&spawn_h, vec![MessageValue::Int(2049)]),
    ] {
        let probe = handle.spawn_with_heap(&sender_mod, quota, 1024).unwrap();
        let mut t = handle
            .request_values(probe, handler, &args, 10_000_000, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            t.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Failed),
            "2049-entry {} must be rejected under 4097-node budget",
            handler.schema().name
        );
        drop(t);
    }

    drop((handle, scheduler, receiver_mod, sender_mod, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn map_transfer_admission_enforces_sender_export_and_receiver_import_quotas() {
    let budget = MessageTransferBudget::new(16_384, 2 << 20).unwrap();
    let root_quota = Resources {
        bytes: 128 << 20,
        processes: 32,
        messages: 128,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(root_quota);
    let tenant = runtime.tenant_accounted(root_quota).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 16,
            transfer_budget: budget,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let receiver_mod = map_receiver_module();
    let sender_mod = map_sender_module();
    handle
        .register_modules(&[receiver_mod.clone(), sender_mod.clone()])
        .unwrap();
    // 320 KiB covers the 256 KiB execution stack + small 8-entry maps, while
    // rejecting a 4,000-entry bulk import (scratch `bulk` + `seen` + HAMT > 350 KiB).
    handle
        .set_actor_policy(
            &receiver_mod,
            ActorSpawnPolicy {
                heap_records: Some(256),
                limits: Some(Resources {
                    bytes: 320 << 10,
                    processes: 1,
                    messages: 32,
                    requests: 16,
                }),
                outbound_tcp_policy: None,
            },
        )
        .unwrap();

    let tell_h = sender_mod.handler("TellMap").unwrap();
    let spawn_h = sender_mod.handler("SpawnMap").unwrap();
    let recv_verified_h = receiver_mod.handler("Verified").unwrap();

    let sender = handle
        .spawn_with_heap(&sender_mod, root_quota, 512)
        .unwrap();
    let mut t = handle
        .request(sender, &spawn_h, &[8], 2_000_000, Duration::from_secs(5))
        .unwrap();
    let RequestOutcome::Reply(recv_cap) = t.wait(Duration::from_secs(5)).unwrap().unwrap() else {
        panic!("expected small receiver spawn");
    };
    drop(t);
    let receiver = sender.decode_peer(recv_cap).unwrap();
    wait_for_verified(&handle, receiver, &recv_verified_h, 8);

    // Sender submits a 4,000-entry map; receiver's 320 KiB process quota rejects import cleanly.
    let mut t = handle
        .request_values(
            sender,
            &tell_h,
            &[MessageValue::Pid(recv_cap), MessageValue::Int(4000)],
            20_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(1))
    );
    drop(t);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if handle.metrics().failed_messages >= 1 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected receiver import quota failure to be recorded"
        );
        std::thread::sleep(Duration::from_millis(2));
    }

    // Tight sender quota (450 KiB) covers stack + building a 4,000-entry local HAMT.
    // Pure scalar `map<int, int>` shares its immutable HAMT root in O(1) without
    // allocating an export `entries` copy on the sender, so spawn succeeds when
    // the child's detached-init headroom admits `subtree_bytes`...
    let tight_sender = handle
        .spawn_with_heap(
            &sender_mod,
            Resources {
                bytes: 450 << 10,
                processes: 1,
                messages: 16,
                requests: 16,
            },
            256,
        )
        .unwrap();
    let mut t = handle
        .request(
            tight_sender,
            &spawn_h,
            &[4000],
            20_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert!(matches!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(cap)) if cap > 0
    ));
    drop(t);

    // ...while a non-shared map schema (`map<int, float>`) must still allocate the
    // export `entries` reservation on the sender, so the same 450 KiB sender quota
    // rejects export cleanly before publishing.
    let mut float_receiver_mod = map_receiver_module();
    Arc::get_mut(&mut float_receiver_mod.inner)
        .unwrap()
        .manifest
        .schemas
        .maps[0]
        .value = ValueType::Float;
    let mut float_sender_mod = map_sender_module();
    Arc::get_mut(&mut float_sender_mod.inner)
        .unwrap()
        .manifest
        .schemas
        .maps[0]
        .value = ValueType::Float;
    let float_scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 16,
            transfer_budget: budget,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let float_handle = float_scheduler.handle();
    float_handle
        .register_modules(&[float_receiver_mod.clone(), float_sender_mod.clone()])
        .unwrap();
    let float_spawn_h = float_sender_mod.handler("SpawnMap").unwrap();
    let tight_float_sender = float_handle
        .spawn_with_heap(
            &float_sender_mod,
            Resources {
                bytes: 450 << 10,
                processes: 1,
                messages: 16,
                requests: 16,
            },
            256,
        )
        .unwrap();
    let mut t = float_handle
        .request(
            tight_float_sender,
            &float_spawn_h,
            &[4000],
            20_000_000,
            Duration::from_secs(5),
        )
        .unwrap();
    assert_eq!(
        t.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Failed)
    );
    drop(t);

    drop((
        float_handle,
        float_scheduler,
        float_receiver_mod,
        float_sender_mod,
    ));
    drop((handle, scheduler, receiver_mod, sender_mod, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
