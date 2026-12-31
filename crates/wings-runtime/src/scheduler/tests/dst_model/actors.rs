//! Custom `ScalarEntry` actor module and cross-thread outcome ledger for
//! deterministic runtime simulation (`dst_model`).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::module::ModuleData;
use crate::{ScalarModule, scheduler::*};
use wings_abi::{
    CONTROL_CANCELLED, EFFECT_CANCEL_REQUEST, EFFECT_CANCEL_TIMER, EFFECT_DEMONITOR,
    EFFECT_MONITOR, EFFECT_REQUEST, EFFECT_SELF_PID, EFFECT_SEND, EFFECT_SEND_AFTER_SELF,
    EFFECT_TRY_FLAG, EffectRequest, HandlerKind, SCALAR_ABI_VERSION, STATUS_BUDGET_EXHAUSTED,
    STATUS_CANCELLED, STATUS_FAILED, STATUS_INVALID_CONTROL, STATUS_OK, ScalarContext, ScalarEntry,
    ScalarOutput, ValueType,
};
use wings_artifact::{FORMAT_VERSION, Handler, Manifest};

/// Uncommitted sentinel written before returning `STATUS_FAILED`.
/// No healthy actor snapshot or `read` handler may ever observe this value.
pub(super) const DIRTY_SENTINEL: i64 = -999_999;

#[derive(Default)]
struct DstLedger {
    replies: HashMap<i64, Vec<(i64, i64)>>,
    downs: HashMap<(i64, i64), usize>,
}

fn ledger() -> &'static Mutex<DstLedger> {
    static LEDGER: OnceLock<Mutex<DstLedger>> = OnceLock::new();
    LEDGER.get_or_init(|| Mutex::new(DstLedger::default()))
}

pub(super) fn take_replies(req_cap: i64) -> Vec<(i64, i64)> {
    ledger()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replies
        .remove(&req_cap)
        .unwrap_or_default()
}

pub(super) fn take_down_count(watcher_cap: i64, dead_cap: i64) -> usize {
    ledger()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .downs
        .remove(&(watcher_cap, dead_cap))
        .unwrap_or(0)
}

unsafe fn yield_steps(context: *mut ScalarContext, yields: i64) -> u32 {
    if yields <= 0 {
        return STATUS_OK;
    }
    // SAFETY: Caller passes a valid, exclusively owned `ScalarContext`.
    let Some(slow_path) = (unsafe { (*context).slow_path }) else {
        return STATUS_OK;
    };
    for _ in 0..yields.min(6) {
        // SAFETY: `context.control` is a live `AtomicU32` control word for this invocation.
        let flags = unsafe { &*(*context).control }.load(std::sync::atomic::Ordering::Acquire);
        if (flags & CONTROL_CANCELLED) != 0 {
            return STATUS_CANCELLED;
        }
        // SAFETY: `context` remains exclusively owned here.
        if unsafe { (*context).remaining_steps } == 0 {
            return STATUS_BUDGET_EXHAUSTED;
        }
        // SAFETY: `context` remains exclusively owned here.
        unsafe {
            (*context).remaining_steps -= 1;
            (*context).slice_remaining = 0;
        }
        // SAFETY: `slow_path` came from `context` and accepts the same valid pointer.
        let status = unsafe { slow_path(context) };
        if status != STATUS_OK {
            return status;
        }
    }
    STATUS_OK
}

unsafe extern "C" fn init_zero(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this initializer.
    unsafe { (*context).output = ScalarOutput { state: 0, reply: 0 } };
    STATUS_OK
}

unsafe extern "C" fn read_state(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this handler.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn bump_state(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"bump"` declares 2 `Int` parameters `(delta, yields)`.
    let (delta, yields) = unsafe { (*args, *args.add(1)) };
    // SAFETY: `context` is valid and exclusively owned by this handler invocation.
    let status = unsafe { yield_steps(context, yields) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: state.saturating_add(delta.max(0)),
            reply: 0,
        };
    }
    STATUS_OK
}

/// Writes uncommitted `DIRTY_SENTINEL`, optionally fires a side-effect send,
/// and returns `STATUS_FAILED` so runtime rollback semantics are continuously tested.
unsafe extern "C" fn dirty_fail(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"dirty_fail"` declares 1 parameter `(notify_target)`.
    let notify_target = unsafe { *args };
    // SAFETY: Write uncommitted sentinel into `output` before failing.
    unsafe {
        (*context).output = ScalarOutput {
            state: DIRTY_SENTINEL,
            reply: DIRTY_SENTINEL,
        };
    }
    // SAFETY: Read `effect_call` from valid `context`.
    let effect_call = unsafe { (*context).effect_call };
    if notify_target > 0
        && let Some(effect_call) = effect_call
    {
        let bump_args = [1i64, 0i64];
        let req = EffectRequest {
            operation: EFFECT_SEND | EFFECT_TRY_FLAG,
            handler: 1, // bump
            target: notify_target,
            arguments: bump_args.as_ptr(),
            count: 2,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut out = 0i64;
        // SAFETY: `context`, `bump_args`, `req`, and `out` are valid for this call.
        let _ = unsafe { effect_call(context, &req, &mut out) };
    }
    STATUS_FAILED
}

unsafe extern "C" fn arm_timer(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"arm_timer"` declares 2 `Int` parameters `(delay_ms, delta)`.
    let (delay_ms, delta) = unsafe { (*args, *args.add(1)) };
    // SAFETY: Read `effect_call` from valid `context`.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let req = EffectRequest {
        operation: EFFECT_SEND_AFTER_SELF | EFFECT_TRY_FLAG,
        handler: 5, // tick
        target: 0,
        arguments: &delta,
        count: 1,
        context_count: 0,
        callback: 0,
        timeout_ms: delay_ms,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut handle = 0i64;
    // SAFETY: `context`, `delta`, `req`, and `handle` are valid for this call.
    let status = unsafe { effect_call(context, &req, &mut handle) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: handle,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn cancel_timer(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"cancel_timer"` declares 1 parameter `(timer_handle)`.
    let timer_handle = unsafe { *args };
    // SAFETY: Read `effect_call` from valid `context`.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let req = EffectRequest {
        operation: EFFECT_CANCEL_TIMER,
        handler: 0,
        target: timer_handle,
        arguments: std::ptr::null(),
        count: 0,
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut out = 0i64;
    // SAFETY: `context`, `req` (count 0), and `out` are valid for this call.
    let status = unsafe { effect_call(context, &req, &mut out) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    STATUS_OK
}

unsafe extern "C" fn on_tick(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"tick"` declares 1 `Int` parameter `(delta)`.
    let delta = unsafe { *args };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: state.saturating_add(delta.max(0)),
            reply: 0,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn peer_ask(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"peer_ask"` declares 4 parameters `(target, payload, yields, timeout_ms)`.
    let (target, payload, yields, timeout_ms) =
        unsafe { (*args, *args.add(1), *args.add(2), *args.add(3)) };
    // SAFETY: Read `effect_call` from valid `context`.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let call_args = [payload, yields];
    let req = EffectRequest {
        operation: EFFECT_REQUEST | EFFECT_TRY_FLAG,
        handler: 8, // echo_or_yield
        target,
        arguments: call_args.as_ptr(),
        count: 2,
        context_count: 0,
        callback: 9, // on_reply
        timeout_ms,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut req_cap = 0i64;
    // SAFETY: `context`, `call_args`, `req`, and `req_cap` are valid for this call.
    let status = unsafe { effect_call(context, &req, &mut req_cap) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: req_cap,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn cancel_ask(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"cancel_ask"` declares 1 parameter `(req_cap)`.
    let req_cap = unsafe { *args };
    // SAFETY: Read `effect_call` from valid `context`.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let req = EffectRequest {
        operation: EFFECT_CANCEL_REQUEST,
        handler: 0,
        target: req_cap,
        arguments: std::ptr::null(),
        count: 0,
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut out = 0i64;
    // SAFETY: `context`, `req` (count 0), and `out` are valid for this call.
    let status = unsafe { effect_call(context, &req, &mut out) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    STATUS_OK
}

unsafe extern "C" fn echo_or_yield(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"echo_or_yield"` declares 2 parameters `(payload, yields)`.
    let (payload, yields) = unsafe { (*args, *args.add(1)) };
    // SAFETY: `context` is valid and exclusively owned by this handler invocation.
    let status = unsafe { yield_steps(context, yields) };
    if status != STATUS_OK {
        return status;
    }
    if payload < 0 {
        // SAFETY: Write uncommitted sentinel before failing.
        unsafe {
            (*context).output = ScalarOutput {
                state: DIRTY_SENTINEL,
                reply: DIRTY_SENTINEL,
            };
        }
        return STATUS_FAILED;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: payload,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn on_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Reply handler `"on_reply"` declares 3 parameters `(id, status, value)`.
    let (req_id, status_code, value) = unsafe { (*args, *args.add(1), *args.add(2)) };
    ledger()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replies
        .entry(req_id)
        .or_default()
        .push((status_code, value));
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    STATUS_OK
}

unsafe extern "C" fn watch_peer(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"watch_peer"` declares 1 parameter `(target)`.
    let target = unsafe { *args };
    // SAFETY: Read `effect_call` from valid `context`.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let req = EffectRequest {
        operation: EFFECT_MONITOR | EFFECT_TRY_FLAG,
        handler: 11, // on_down
        target,
        arguments: std::ptr::null(),
        count: 0,
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut mon_handle = 0i64;
    // SAFETY: `context`, `req` (count 0), and `mon_handle` are valid for this call.
    let status = unsafe { effect_call(context, &req, &mut mon_handle) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: mon_handle,
        };
    }
    STATUS_OK
}

unsafe extern "C" fn on_down(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Down handler `"on_down"` declares 2 parameters `(dead, reason)`.
    let dead = unsafe { *args };
    // SAFETY: Read `self_pid` and `effect_call` from valid `context`.
    let (mut self_pid, effect_call) = unsafe { ((*context).self_pid, (*context).effect_call) };
    if self_pid == 0
        && let Some(effect_call) = effect_call
    {
        let req = EffectRequest {
            operation: EFFECT_SELF_PID,
            handler: 0,
            target: 0,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut out = 0i64;
        // SAFETY: `context`, `req` (count 0), and `out` are valid for this call.
        if unsafe { effect_call(context, &req, &mut out) } == STATUS_OK {
            self_pid = out;
        }
    }
    *ledger()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .downs
        .entry((self_pid, dead))
        .or_default() += 1;
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    STATUS_OK
}

unsafe extern "C" fn unwatch_peer(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"unwatch_peer"` declares 1 parameter `(mon_handle)`.
    let mon_handle = unsafe { *args };
    // SAFETY: Read `effect_call` from valid `context`.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return STATUS_INVALID_CONTROL;
    };
    let req = EffectRequest {
        operation: EFFECT_DEMONITOR,
        handler: 0,
        target: mon_handle,
        arguments: std::ptr::null(),
        count: 0,
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut out = 0i64;
    // SAFETY: `context`, `req` (count 0), and `out` are valid for this call.
    let status = unsafe { effect_call(context, &req, &mut out) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    STATUS_OK
}

pub(super) fn dst_actor_module() -> ScalarModule {
    let h = |name: &str, kind: HandlerKind, params: &[(&str, ValueType)], reply| Handler {
        public: !kind.is_system(),
        source_line: None,
        name: name.into(),
        kind,
        parameters: params.iter().map(|(n, t)| ((*n).into(), *t)).collect(),
        reply,
        source_parameters: None,
        context: Vec::new(),
        completion: (kind == HandlerKind::Reply)
            .then(|| params.get(2).map(|(_, t)| *t))
            .flatten(),
    };
    use HandlerKind::{Down, Message, Reply, Request};
    use ValueType::{Int, Pid, RequestId};

    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "DstWorker".into(),
        state: Int,
        init_parameters: Vec::new(),
        init_source_parameters: None,
        schemas: wings_abi::TypeSchemas::default(),
        handlers: vec![
            h("read", Request, &[], Some(Int)),
            h("bump", Message, &[("delta", Int), ("yields", Int)], None),
            h("dirty_fail", Message, &[("notify", Int)], None),
            h(
                "arm_timer",
                Request,
                &[("delay", Int), ("delta", Int)],
                Some(Int),
            ),
            h("cancel_timer", Message, &[("timer", Int)], None),
            h("tick", Message, &[("delta", Int)], None),
            h(
                "peer_ask",
                Request,
                &[
                    ("target", Pid),
                    ("payload", Int),
                    ("yields", Int),
                    ("timeout", Int),
                ],
                Some(Int),
            ),
            h("cancel_ask", Message, &[("req", Int)], None),
            h(
                "echo_or_yield",
                Request,
                &[("payload", Int), ("yields", Int)],
                Some(Int),
            ),
            h(
                "on_reply",
                Reply,
                &[("id", RequestId), ("status", Int), ("value", Int)],
                None,
            ),
            h("watch_peer", Request, &[("target", Pid)], Some(Int)),
            h("on_down", Down, &[("dead", Pid), ("reason", Int)], None),
            h("unwatch_peer", Message, &[("mon", Int)], None),
        ],
        uses_heap: false,
        capabilities: Vec::new(),
        supervisor: None,
        functions: Vec::new(),
    };
    let entries: Vec<ScalarEntry> = vec![
        read_state,
        bump_state,
        dirty_fail,
        arm_timer,
        cancel_timer,
        on_tick,
        peer_ask,
        cancel_ask,
        echo_or_yield,
        on_reply,
        watch_peer,
        on_down,
        unwatch_peer,
    ];
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: init_zero,
            entries: entries.into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            type_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}
