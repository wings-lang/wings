//! P1-1 acceptance tests: O(1) cross-actor HAMT root sharing for verified
//! pure-scalar `map<int, int>` and `map<int, bool>`, copy-on-write path
//! isolation, physical node ownership accounting across sender exit, receiver
//! rejection, and request cancellation.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use wings_abi::{
    EFFECT_CANCEL_REQUEST, EFFECT_COMPLETE_REPLY, EFFECT_DEFER_REPLY, EFFECT_REQUEST_ACTOR,
    EFFECT_SEND_ACTOR, EFFECT_SPAWN_ACTOR, EFFECT_TRY_FLAG, EffectRequest, HEAP_MAP_EMPTY,
    HEAP_MAP_GET, HEAP_MAP_LEN, HEAP_MAP_SET, HEAP_OP_INPLACE_FLAG, HandlerKind, MapSchema,
    STATUS_INVALID_CONTROL, STATUS_OK, SUBMIT_REJECT_TARGET_FULL, ScalarContext, ScalarEntry,
    ScalarOutput, SchemaSet, ShadowFrame, ValueType,
};
use wings_artifact::Handler;

use super::*;
use crate::heap::RecordHeap;
use crate::heap::map::{MapEntry, hash_scalar_key};
use crate::message_values::{
    MessageTransferBudget, ScalarMapKind, SharedScalarMap, TypedValidateError, TypedValue,
};

unsafe fn build_map_entries(
    context: *mut ScalarContext,
    count: i64,
    is_bool: bool,
    dirty_bool: bool,
) -> Result<u64, u32> {
    // SAFETY: Caller supplies a valid active `ScalarContext`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return Err(STATUS_INVALID_CONTROL);
        };
        let mut map = 0u64;
        let status = heap_call(context, HEAP_MAP_EMPTY, 0, &mut map);
        if status != STATUS_OK {
            return Err(status);
        }
        for k in 0..count {
            let val = if dirty_bool && k == 0 {
                2
            } else if is_bool {
                k & 1
            } else {
                k * 10 + 7
            };
            let frame = ShadowFrame {
                previous: (*context).roots,
                slots: &map,
                count: 1,
            };
            (*context).roots = &frame;
            let args = [map as i64, k, val];
            let mut next = 0u64;
            let op = HEAP_MAP_SET | HEAP_OP_INPLACE_FLAG;
            let status = heap_call(context, op, args.as_ptr() as usize as u64, &mut next);
            (*context).roots = frame.previous;
            if status != STATUS_OK {
                return Err(status);
            }
            map = next;
        }
        Ok(map)
    }
}

unsafe extern "C" fn map_actor_init_empty(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid `ScalarContext` for initializer.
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
    }
    STATUS_OK
}

unsafe extern "C" fn map_actor_init_from_arg(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes imported `map` reference in `a0`.
    unsafe {
        (*context).output = ScalarOutput {
            state: a0,
            reply: 0,
        };
    }
    STATUS_OK
}

// Handler 0: Store(m) -> sets state = m
unsafe extern "C" fn h_store(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` and imported map ref in `a0`.
    unsafe {
        (*context).output = ScalarOutput {
            state: a0,
            reply: 0,
        };
    }
    STATUS_OK
}

// Handler 1: EchoDirect(m) -> m (also updates state = m)
unsafe extern "C" fn h_echo_direct(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` and imported map ref in `a0`.
    unsafe {
        (*context).output = ScalarOutput {
            state: a0,
            reply: a0,
        };
    }
    STATUS_OK
}

// Handler 2: EchoDeferred(m) -> m via DeferReply + CompleteReply
unsafe extern "C" fn h_echo_deferred(
    _state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` with `effect_call` and `heap_call`.
    unsafe {
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let root = a0 as u64;
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &root,
            count: 1,
        };
        (*context).roots = &frame;

        let defer_req = EffectRequest {
            operation: EFFECT_DEFER_REPLY,
            handler: 0,
            target: 0,
            callback: 0,
            timeout_ms: 0,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut reply_handle = 0i64;
        let status = effect_call(context, &defer_req, &mut reply_handle);
        if status != STATUS_OK {
            (*context).roots = frame.previous;
            return status;
        }

        let complete_args = [a0];
        let complete_req = EffectRequest {
            operation: EFFECT_COMPLETE_REPLY,
            handler: 0,
            target: reply_handle,
            callback: 0,
            timeout_ms: 0,
            arguments: complete_args.as_ptr(),
            count: 1,
            context_count: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut ok_flag = 0i64;
        let status = effect_call(context, &complete_req, &mut ok_flag);
        if status != STATUS_OK {
            (*context).roots = frame.previous;
            return status;
        }

        // Return an empty map as the unused trailing output so callers only
        // observe the non-empty map if `CompleteReply` actually delivered it.
        let mut empty = 0u64;
        let status = heap_call(context, HEAP_MAP_EMPTY, 0, &mut empty);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: a0,
            reply: empty as i64,
        };
    }
    STATUS_OK
}

// Handler 3: MutateKey(key, val, inplace) -> new len
unsafe extern "C" fn h_mutate_key(
    state: i64,
    key: i64,
    val: i64,
    inplace: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` and live map ref in `state`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let args = [state, key, val];
        let mut next = 0u64;
        let op = if inplace != 0 {
            HEAP_MAP_SET | HEAP_OP_INPLACE_FLAG
        } else {
            HEAP_MAP_SET
        };
        let status = heap_call(context, op, args.as_ptr() as usize as u64, &mut next);
        if status != STATUS_OK {
            return status;
        }
        let frame = ShadowFrame {
            previous: (*context).roots,
            slots: &next,
            count: 1,
        };
        (*context).roots = &frame;
        let mut len = 0u64;
        let status = heap_call(context, HEAP_MAP_LEN, next, &mut len);
        (*context).roots = frame.previous;
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state: next as i64,
            reply: len as i64,
        };
    }
    STATUS_OK
}

// Handler 4: GetKey(key) -> value or -1 if missing
unsafe extern "C" fn h_get_key(
    state: i64,
    key: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` and live map ref in `state`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let args = [state, key, 0];
        let mut contains = 0u64;
        let status = heap_call(
            context,
            wings_abi::HEAP_MAP_CONTAINS,
            args.as_ptr() as usize as u64,
            &mut contains,
        );
        if status != STATUS_OK {
            return status;
        }
        let reply = if contains != 0 {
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
            val as i64
        } else {
            -1
        };
        (*context).output = ScalarOutput { state, reply };
    }
    STATUS_OK
}

// Handler 5: Len() -> int
unsafe extern "C" fn h_len(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext` and live map ref in `state`.
    unsafe {
        let Some(heap_call) = (*context).heap_call else {
            return STATUS_INVALID_CONTROL;
        };
        let mut len = 0u64;
        let status = heap_call(context, HEAP_MAP_LEN, state as u64, &mut len);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: len as i64,
        };
    }
    STATUS_OK
}

// Handler 6: Build(count, mode) -> len (mode: 0=int, 1=bool, 2=dirty bool)
unsafe extern "C" fn h_build(
    _state: i64,
    count: i64,
    mode: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        let map = match build_map_entries(context, count, mode == 1, mode == 2) {
            Ok(m) => m,
            Err(status) => return status,
        };
        (*context).output = ScalarOutput {
            state: map as i64,
            reply: count,
        };
    }
    STATUS_OK
}

// Handler 7: SendStateTo(target, is_try) -> int (0 on ok, or try reject code)
unsafe extern "C" fn h_send_state_to(
    state: i64,
    target: i64,
    is_try: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let args = [state];
        let req = EffectRequest {
            operation: if is_try != 0 {
                EFFECT_SEND_ACTOR | EFFECT_TRY_FLAG
            } else {
                EFFECT_SEND_ACTOR
            },
            handler: wings_abi::encode_actor_handler(0, 0).unwrap(),
            target,
            callback: 0,
            timeout_ms: 0,
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut out = 0i64;
        let status = effect_call(context, &req, &mut out);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput { state, reply: out };
    }
    STATUS_OK
}

// Handler 8: AskEcho(target, deferred) -> req_id
unsafe extern "C" fn h_ask_echo(
    state: i64,
    target: i64,
    deferred: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let target_handler = if deferred != 0 { 2 } else { 1 };
        let args = [state];
        let req = EffectRequest {
            operation: EFFECT_REQUEST_ACTOR,
            handler: wings_abi::encode_actor_handler(0, target_handler).unwrap(),
            target,
            callback: 12, // OnEcho
            timeout_ms: 5_000,
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut req_id = 0i64;
        let status = effect_call(context, &req, &mut req_id);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: req_id,
        };
    }
    STATUS_OK
}

// Handler 9: AskThenCancel(target) -> 1
unsafe extern "C" fn h_ask_then_cancel(
    state: i64,
    target: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let args = [state];
        let req = EffectRequest {
            operation: EFFECT_REQUEST_ACTOR,
            handler: wings_abi::encode_actor_handler(0, 1).unwrap(),
            target,
            callback: 12, // OnEcho
            timeout_ms: 5_000,
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut req_id = 0i64;
        let status = effect_call(context, &req, &mut req_id);
        if status != STATUS_OK {
            return status;
        }
        let cancel_req = EffectRequest {
            operation: EFFECT_CANCEL_REQUEST,
            handler: 0,
            target: req_id,
            callback: 0,
            timeout_ms: 0,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut cancel_out = 0i64;
        let status = effect_call(context, &cancel_req, &mut cancel_out);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput { state, reply: 1 };
    }
    STATUS_OK
}

// Handler 10: SpawnChildWithState() -> pid
unsafe extern "C" fn h_spawn_child_with_state(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        let Some(effect_call) = (*context).effect_call else {
            return STATUS_INVALID_CONTROL;
        };
        let args = [state];
        let req = EffectRequest {
            operation: EFFECT_SPAWN_ACTOR,
            handler: 1, // SpawnedMapActor at registered index 1
            target: 0,
            callback: 0,
            timeout_ms: 0,
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            list_mask: 1,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut child_cap = 0i64;
        let status = effect_call(context, &req, &mut child_cap);
        if status != STATUS_OK {
            return status;
        }
        (*context).output = ScalarOutput {
            state,
            reply: child_cap,
        };
    }
    STATUS_OK
}

// Handler 11: ReturnState() -> map
unsafe extern "C" fn h_return_state(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        };
    }
    STATUS_OK
}

// Handler 12: OnEcho(req, status, value) -> sets state = value when status == 0
unsafe extern "C" fn h_on_echo(
    state: i64,
    _req: i64,
    status: i64,
    value: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        (*context).output = ScalarOutput {
            state: if status == 0 { value } else { state },
            reply: 0,
        };
    }
    STATUS_OK
}

static BLOCK_GATE: AtomicBool = AtomicBool::new(false);

// Handler 13: WaitGate() -> spins briefly while BLOCK_GATE is set (used to test full mailbox)
unsafe extern "C" fn h_wait_gate(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes valid `ScalarContext`.
    unsafe {
        while BLOCK_GATE.load(Ordering::Acquire) {
            let st = checkpoint(context);
            if st != STATUS_OK {
                return st;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        (*context).output = ScalarOutput { state, reply: 1 };
    }
    STATUS_OK
}

fn build_map_actor_pair(val_ty: ValueType) -> (ScalarModule, ScalarModule) {
    let map_ty = ValueType::MapRef(0);
    let schemas = wings_abi::TypeSchemas {
        maps: vec![MapSchema {
            key: ValueType::Int,
            value: val_ty,
        }],
        ..wings_abi::TypeSchemas::default()
    };
    let handlers = vec![
        Handler {
            public: true,
            source_line: None,
            name: "Store".into(),
            kind: HandlerKind::Message,
            parameters: vec![("m".into(), map_ty)],
            reply: None,
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "EchoDirect".into(),
            kind: HandlerKind::Request,
            parameters: vec![("m".into(), map_ty)],
            reply: Some(map_ty),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "EchoDeferred".into(),
            kind: HandlerKind::Request,
            parameters: vec![("m".into(), map_ty)],
            reply: Some(map_ty),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "MutateKey".into(),
            kind: HandlerKind::Request,
            parameters: vec![
                ("key".into(), ValueType::Int),
                ("val".into(), ValueType::Int),
                ("inplace".into(), ValueType::Int),
            ],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "GetKey".into(),
            kind: HandlerKind::Request,
            parameters: vec![("key".into(), ValueType::Int)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "Len".into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "Build".into(),
            kind: HandlerKind::Request,
            parameters: vec![
                ("count".into(), ValueType::Int),
                ("mode".into(), ValueType::Int),
            ],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "SendStateTo".into(),
            kind: HandlerKind::Request,
            parameters: vec![
                ("target".into(), ValueType::Pid),
                ("is_try".into(), ValueType::Int),
            ],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "AskEcho".into(),
            kind: HandlerKind::Request,
            parameters: vec![
                ("target".into(), ValueType::Pid),
                ("deferred".into(), ValueType::Int),
            ],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "AskThenCancel".into(),
            kind: HandlerKind::Request,
            parameters: vec![("target".into(), ValueType::Pid)],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "SpawnChildWithState".into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(ValueType::Pid),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: true,
            source_line: None,
            name: "ReturnState".into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(map_ty),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
        Handler {
            public: false,
            source_line: None,
            name: "OnEcho".into(),
            kind: HandlerKind::Reply,
            parameters: vec![
                ("req".into(), ValueType::RequestId),
                ("status".into(), ValueType::Int),
                ("value".into(), map_ty),
            ],
            reply: None,
            source_parameters: None,
            context: vec![],
            completion: Some(map_ty),
        },
        Handler {
            public: true,
            source_line: None,
            name: "WaitGate".into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        },
    ];
    let entries: Box<[ScalarEntry]> = vec![
        h_store as ScalarEntry,
        h_echo_direct as ScalarEntry,
        h_echo_deferred as ScalarEntry,
        h_mutate_key as ScalarEntry,
        h_get_key as ScalarEntry,
        h_len as ScalarEntry,
        h_build as ScalarEntry,
        h_send_state_to as ScalarEntry,
        h_ask_echo as ScalarEntry,
        h_ask_then_cancel as ScalarEntry,
        h_spawn_child_with_state as ScalarEntry,
        h_return_state as ScalarEntry,
        h_on_echo as ScalarEntry,
        h_wait_gate as ScalarEntry,
    ]
    .into_boxed_slice();

    let make = |process: &str, init_params: Vec<(String, ValueType)>, init: ScalarEntry| {
        let manifest = Manifest {
            format: FORMAT_VERSION,
            abi: SCALAR_ABI_VERSION,
            target: wings_abi::host_target().unwrap().into(),
            process: process.into(),
            state: map_ty,
            init_parameters: init_params,
            init_source_parameters: None,
            handlers: handlers.clone(),
            schemas: schemas.clone(),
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
                initializer: init,
                entries: entries.clone(),
                direct_entries: Box::new([]),
                direct_meta: Box::new([]),
                aot_layouts: std::sync::OnceLock::new(),
                type_schemas: std::sync::OnceLock::new(),
                _image: None,
                lease: None,
            }),
        }
    };

    (
        make("MapActor", vec![], map_actor_init_empty),
        make(
            "SpawnedMapActor",
            vec![("init_map".into(), map_ty)],
            map_actor_init_from_arg,
        ),
    )
}

fn call_int(
    handle: &SchedulerHandle,
    pid: SchedulerPid,
    handler: &HandlerId,
    args: &[MessageValue<'_>],
) -> i64 {
    let mut req = handle
        .request_values(pid, handler, args, 20_000_000, Duration::from_secs(5))
        .unwrap();
    match req.wait(Duration::from_secs(5)).unwrap() {
        Some(RequestOutcome::Reply(v)) => v,
        other => panic!(
            "expected Reply(int) from {}, got {other:?}",
            handler.schema().name
        ),
    }
}

fn wait_len(handle: &SchedulerHandle, pid: SchedulerPid, len_h: &HandlerId, expected: i64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if call_int(handle, pid, len_h, &[]) == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for map len == {expected}"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

mod lifecycle;
mod transfer;
