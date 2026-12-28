use super::*;
use std::time::Duration;
use wings_abi::{
    EFFECT_CANCEL_REQUEST, EFFECT_REQUEST, EFFECT_SEND_AFTER_SELF, EffectRequest, HandlerKind,
    STATUS_FAILED,
};

fn quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 128,
        requests: 64,
    }
}

fn virtual_config(trace_capacity: usize) -> SchedulerConfig {
    SchedulerConfig {
        workers: 1,
        capacity: 16,
        requests: 16,
        virtual_time: true,
        trace_capacity,
        ..SchedulerConfig::default()
    }
}

fn req_reply(mut ticket: IngressRequest) -> i64 {
    match ticket.wait(Duration::from_secs(3)).unwrap().unwrap() {
        RequestOutcome::Reply(val) => val,
        other => panic!("expected scalar reply, got {other:?}"),
    }
}

// --- Test actors ---

unsafe extern "C" fn init_zero(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this initializer invocation.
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
    // SAFETY: Runtime passes a valid mutable `ScalarContext` for this handler invocation.
    unsafe {
        (*context).output = ScalarOutput {
            state,
            reply: state,
        }
    };
    STATUS_OK
}

unsafe extern "C" fn echo_reply(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"echo"` declares 1 `Int` parameter (`v`).
    let v = unsafe { *args };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply: v } };
    STATUS_OK
}

/// Target handler that deliberately leaves the reply deferred by returning
/// `STATUS_FAILED` only when `arg == -1`, or replies immediately otherwise.
/// For delayed-reply tests we use a separate responder that sends a `send_after`
/// to itself before replying or holds a request via a slow handler.
unsafe extern "C" fn fail_handler(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    _context: *mut ScalarContext,
) -> u32 {
    STATUS_FAILED
}

/// Schedules `send_after(delay_ms, tick(value))` to self.
unsafe extern "C" fn arm_timer(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"arm_timer"` declares 2 `Int` parameters `(delay, value)`.
    let (delay_ms, value) = unsafe { (*args, *args.add(1)) };
    let req = EffectRequest {
        operation: EFFECT_SEND_AFTER_SELF,
        handler: 2, // tick
        target: 0,
        arguments: &value,
        count: 1,
        context_count: 0,
        callback: 0,
        timeout_ms: delay_ms,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut out = 0i64;
    // SAFETY: `context` is valid with `effect_call` set; `value`, `req`, and `out` live for the call.
    let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut out) };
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
    // SAFETY: `"tick"` declares 1 `Int` parameter (`value`).
    let value = unsafe { *args };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: state + value,
            reply: 0,
        }
    };
    STATUS_OK
}

/// Sends `ask(target, handler_idx, [arg], timeout: timeout_ms, then: on_done)`
/// and stores the returned request capability in `state`.
unsafe extern "C" fn start_ask(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: `"start_ask"` declares 4 parameters `(target, handler, payload, timeout)`.
    let (target, target_handler, payload, timeout_ms) =
        unsafe { (*args, *args.add(1) as u32, *args.add(2), *args.add(3)) };
    let req = EffectRequest {
        operation: EFFECT_REQUEST,
        handler: target_handler,
        target,
        arguments: &payload,
        count: 1,
        context_count: 0,
        callback: 4, // on_done
        timeout_ms,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut req_id = 0i64;
    // SAFETY: `context` is valid with `effect_call` set; `payload`, `req`, and `req_id` live for the call.
    let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut req_id) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: req_id,
            reply: req_id,
        }
    };
    STATUS_OK
}

/// Cancels the request capability currently stored in `state`.
unsafe extern "C" fn cancel_current(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let req = EffectRequest {
        operation: EFFECT_CANCEL_REQUEST,
        handler: 0,
        target: state,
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
    // SAFETY: `context` is valid with `effect_call` set; `req` and `out` live for the call.
    let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut out) };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
    STATUS_OK
}

/// Completion callback `(req, status, value)` -> encodes `status * 1000 + value`.
/// Status codes: 0 = Reply, 1 = TimedOut, 2 = Cancelled, 3 = Failed.
unsafe extern "C" fn on_done(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Reply handler `"on_done"` declares 3 parameters `(id, status, value)`.
    let (status_code, value) = unsafe { (*args.add(1), *args.add(2)) };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: status_code * 1000 + value,
            reply: 0,
        }
    };
    STATUS_OK
}

/// Handler that yields until cancelled or never replies — simulates a slow peer
/// by using `wings_abi::STATUS_OK` without setting a reply? No, scalar request
/// handlers auto-reply. Instead we test `ask` timeouts with a peer whose mailbox
/// is paused/busy OR with an async hostcall capability that stays pending until
/// resolved by the test!
fn test_module(name: &str) -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: name.into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![
            Handler {
                public: true,
                source_line: None,
                name: "read".into(),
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
                name: "arm_timer".into(),
                kind: HandlerKind::Message,
                parameters: vec![
                    ("delay".into(), ValueType::Int),
                    ("value".into(), ValueType::Int),
                ],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "tick".into(),
                kind: HandlerKind::Message,
                parameters: vec![("value".into(), ValueType::Int)],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "start_ask".into(),
                kind: HandlerKind::Request,
                parameters: vec![
                    ("target".into(), ValueType::Pid),
                    ("handler".into(), ValueType::Int),
                    ("payload".into(), ValueType::Int),
                    ("timeout".into(), ValueType::Int),
                ],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: false,
                source_line: None,
                name: "on_done".into(),
                kind: HandlerKind::Reply,
                parameters: vec![
                    ("id".into(), ValueType::RequestId),
                    ("status".into(), ValueType::Int),
                    ("value".into(), ValueType::Int),
                ],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "cancel".into(),
                kind: HandlerKind::Message,
                parameters: vec![],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "echo".into(),
                kind: HandlerKind::Request,
                parameters: vec![("v".into(), ValueType::Int)],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "crash".into(),
                kind: HandlerKind::Message,
                parameters: vec![],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
        ],
        records: vec![],
        list_schemas: vec![],
        map_schemas: Vec::new(),
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: init_zero,
            entries: vec![
                read_state as ScalarEntry,
                arm_timer as ScalarEntry,
                on_tick as ScalarEntry,
                start_ask as ScalarEntry,
                on_done as ScalarEntry,
                cancel_current as ScalarEntry,
                echo_reply as ScalarEntry,
                fail_handler as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

/// Async capability that stays pending until the test releases a barrier
/// (or is cancelled by timeout/cancel).
struct HoldCapability {
    release: Arc<(std::sync::Mutex<Option<Vec<u8>>>, std::sync::Condvar)>,
}

impl AsyncHostCapability for HoldCapability {
    fn name(&self) -> &str {
        "test.hold"
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        _payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let (lock, cvar) = &*self.release;
        let mut guard = lock.lock().unwrap();
        loop {
            context.check_control()?;
            if let Some(reply) = guard.as_ref() {
                return context.respond(reply);
            }
            let (g, _) = cvar.wait_timeout(guard, Duration::from_millis(5)).unwrap();
            guard = g;
        }
    }
}

unsafe extern "C" fn on_io_done(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    args: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    // SAFETY: Reply handler `"on_io"` declares 3 parameters `(id, status, value)`.
    let status_code = unsafe { *args.add(1) };
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: status_code + 100,
            reply: 0,
        }
    };
    STATUS_OK
}

fn io_module() -> ScalarModule {
    let manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "IoProbe".into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![
            Handler {
                public: true,
                source_line: None,
                name: "read".into(),
                kind: HandlerKind::Request,
                parameters: vec![],
                reply: Some(ValueType::Int),
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: false,
                source_line: None,
                name: "on_io".into(),
                kind: HandlerKind::Reply,
                parameters: vec![
                    ("id".into(), ValueType::RequestId),
                    ("status".into(), ValueType::Int),
                    ("value".into(), ValueType::BytesRef),
                ],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
            Handler {
                public: true,
                source_line: None,
                name: "cancel_id".into(),
                kind: HandlerKind::Message,
                parameters: vec![("id".into(), ValueType::Int)],
                reply: None,
                source_parameters: None,
                context: vec![],
                completion: None,
            },
        ],
        records: vec![],
        list_schemas: vec![],
        map_schemas: Vec::new(),
        uses_heap: true,
        capabilities: vec![("test.hold".into(), true)],
        supervisor: None,
        functions: Vec::new(),
    };
    manifest.validate().unwrap();
    unsafe extern "C" fn cancel_arg(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        args: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        // SAFETY: `"cancel_id"` declares 1 `Int` parameter (`id`).
        let req_id = unsafe { *args };
        let req = EffectRequest {
            operation: EFFECT_CANCEL_REQUEST,
            handler: 0,
            target: req_id,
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
        // SAFETY: `context` is valid with `effect_call` set; `req` and `out` live for the call.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut out) };
        if status != STATUS_OK {
            return status;
        }
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { (*context).output = ScalarOutput { state, reply: 0 } };
        STATUS_OK
    }
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: init_zero,
            entries: vec![
                read_state as ScalarEntry,
                on_io_done as ScalarEntry,
                cancel_arg as ScalarEntry,
            ]
            .into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    }
}

#[test]
fn virtual_time_is_rejected_outside_test_mode() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    assert_eq!(handle.virtual_now_ms(), None);
    assert!(handle.advance_time(Duration::from_millis(1)).is_err());
    assert!(handle.advance_to_next_deadline().is_err());
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn advance_to_next_deadline_reaches_the_armed_timer() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(&tenant, virtual_config(0)).unwrap();
    let handle = scheduler.handle();
    let timer_mod = test_module("TimerProbe");
    let timer_pid = handle.spawn(&timer_mod, quota()).unwrap();
    let arm = timer_mod.handler("arm_timer").unwrap();
    let read = timer_mod.handler("read").unwrap();

    assert_eq!(handle.advance_to_next_deadline().unwrap(), None);
    handle.send(timer_pid, &arm, &[500, 42], 64).unwrap();
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    assert_eq!(handle.advance_to_next_deadline().unwrap(), Some(500));
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    assert_eq!(
        req_reply(
            handle
                .request(timer_pid, &read, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        42
    );
    assert_eq!(handle.advance_to_next_deadline().unwrap(), None);

    handle.stop(timer_pid).unwrap();
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn virtual_time_timer_and_request_timeout_at_499ms_vs_500ms() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(&tenant, virtual_config(64)).unwrap();
    let handle = scheduler.handle();
    let release = Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
    handle.register_async_capability(Arc::new(HoldCapability {
        release: release.clone(),
    }));
    handle.grant_default_capability("test.hold");

    let timer_mod = test_module("TimerProbe");
    let io_mod = io_module();
    let timer_pid = handle.spawn(&timer_mod, quota()).unwrap();
    let io_pid = handle.spawn(&io_mod, quota()).unwrap();

    let arm = timer_mod.handler("arm_timer").unwrap();
    let read_timer = timer_mod.handler("read").unwrap();
    let on_io = io_mod.handler("on_io").unwrap();
    let read_io = io_mod.handler("read").unwrap();

    handle.send(timer_pid, &arm, &[500, 42], 64).unwrap();
    handle
        .submit_async_io(
            io_pid,
            &on_io,
            "test.hold",
            b"go",
            Duration::from_millis(500),
            64,
        )
        .unwrap();
    assert!(handle.wait_quiescent(Duration::from_secs(2)));

    // Advance to 499ms: both timer and 500ms request must still be pending.
    assert_eq!(
        handle.advance_time(Duration::from_millis(499)).unwrap(),
        499
    );
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    assert_eq!(
        req_reply(
            handle
                .request(timer_pid, &read_timer, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        0
    );
    assert_eq!(
        req_reply(
            handle
                .request(io_pid, &read_io, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        0
    );

    // Advance 1ms to 500ms: both timer and timeout fire immediately.
    assert_eq!(handle.advance_time(Duration::from_millis(1)).unwrap(), 500);
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    assert_eq!(
        req_reply(
            handle
                .request(timer_pid, &read_timer, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        42
    );
    // TimedOut status is 1 -> state becomes 101.
    assert_eq!(
        req_reply(
            handle
                .request(io_pid, &read_io, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        101
    );

    // Late reply after timeout must be ignored.
    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = Some(b"late".to_vec());
        cvar.notify_all();
    }
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    assert_eq!(
        req_reply(
            handle
                .request(io_pid, &read_io, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        101
    );

    handle.stop(timer_pid).unwrap();
    handle.stop(io_pid).unwrap();
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn virtual_time_reply_before_timeout_and_cancel_race() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(&tenant, virtual_config(0)).unwrap();
    let handle = scheduler.handle();

    // 1) Reply before timeout.
    let m = test_module("AskPeer");
    let caller = handle.spawn(&m, quota()).unwrap();
    let callee = handle.spawn(&m, quota()).unwrap();
    let start_ask = m.handler("start_ask").unwrap();
    let read = m.handler("read").unwrap();
    let _req_id = req_reply(
        handle
            .request_values(
                caller,
                &start_ask,
                &[
                    MessageValue::Pid(callee.encode_capability()),
                    MessageValue::Int(6),
                    MessageValue::Int(77),
                    MessageValue::Int(500),
                ],
                128,
                Duration::from_secs(1),
            )
            .unwrap(),
    );
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    // Reply status 0 -> 0*1000 + 77 = 77; advancing past 500ms keeps 77.
    assert_eq!(
        req_reply(
            handle
                .request(caller, &read, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        77
    );
    handle.advance_time(Duration::from_millis(600)).unwrap();
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    assert_eq!(
        req_reply(
            handle
                .request(caller, &read, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        77
    );

    // 2) Cancel before deadline delivers Cancelled (status 2 -> 102).
    let release = Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new()));
    handle.register_async_capability(Arc::new(HoldCapability {
        release: release.clone(),
    }));
    handle.grant_default_capability("test.hold");
    let io_mod = io_module();
    let io_pid = handle.spawn(&io_mod, quota()).unwrap();
    let on_io = io_mod.handler("on_io").unwrap();
    let cancel_id = io_mod.handler("cancel_id").unwrap();
    let read_io = io_mod.handler("read").unwrap();
    let req_cap = handle
        .submit_async_io(
            io_pid,
            &on_io,
            "test.hold",
            b"go",
            Duration::from_millis(500),
            64,
        )
        .unwrap();
    handle.advance_time(Duration::from_millis(200)).unwrap();
    handle.send(io_pid, &cancel_id, &[req_cap], 64).unwrap();
    assert!(handle.wait_quiescent(Duration::from_secs(2)));
    assert_eq!(
        req_reply(
            handle
                .request(io_pid, &read_io, &[], 64, Duration::from_secs(1))
                .unwrap()
        ),
        102
    );

    // Release background job so drop doesn't wait.
    {
        let (lock, cvar) = &*release;
        *lock.lock().unwrap() = Some(b"done".to_vec());
        cvar.notify_all();
    }
    handle.stop(caller).unwrap();
    handle.stop(callee).unwrap();
    handle.stop(io_pid).unwrap();
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

fn wait_sup_event(supervisor: &mut SchedulerSupervisor) -> SchedulerSupervisorEvent {
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        if let Some(ev) = supervisor.poll() {
            return ev;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for supervisor event"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn virtual_time_supervision_restart_window_without_real_sleep() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let mut supervisor = SchedulerSupervisor::new(&tenant, virtual_config(0)).unwrap();
    let handle = supervisor.handle();
    let m = test_module("SupervisedWorker");
    let crash = m.handler("crash").unwrap();
    // Allow at most 1 restart within 500ms.
    let policy = RestartPolicy::OnFailure {
        max_restarts: 1,
        within: Duration::from_millis(500),
    };
    let child1 = supervisor.spawn(&m, quota(), policy).unwrap();
    let mut pid = supervisor.current_pid(child1).unwrap();

    // First failure at t=0ms -> restarted.
    handle.send(pid, &crash, &[], 64).unwrap();
    let ev1 = wait_sup_event(&mut supervisor);
    pid = match ev1.restart {
        SchedulerRestartStatus::Restarted(new_pid) => new_pid,
        other => panic!("expected first restart, got {other:?}"),
    };

    // Advance 499ms -> still inside 500ms window; second failure exceeds intensity.
    handle.advance_time(Duration::from_millis(499)).unwrap();
    handle.send(pid, &crash, &[], 64).unwrap();
    let ev2 = wait_sup_event(&mut supervisor);
    assert_eq!(ev2.restart, SchedulerRestartStatus::IntensityExceeded);

    // Spawn another worker, fail once at t=499ms, then advance 501ms to expire window.
    let child2 = supervisor.spawn(&m, quota(), policy).unwrap();
    let pid2 = supervisor.current_pid(child2).unwrap();
    handle.send(pid2, &crash, &[], 64).unwrap();
    let ev3 = wait_sup_event(&mut supervisor);
    let pid3 = match ev3.restart {
        SchedulerRestartStatus::Restarted(new_pid) => new_pid,
        other => panic!("expected restart, got {other:?}"),
    };
    handle.advance_time(Duration::from_millis(501)).unwrap();
    handle.send(pid3, &crash, &[], 64).unwrap();
    let ev4 = wait_sup_event(&mut supervisor);
    assert!(matches!(ev4.restart, SchedulerRestartStatus::Restarted(_)));

    drop((supervisor, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn deterministic_trace_replays_and_detects_divergence_and_truncation() {
    fn run_once(extra_tick: bool, trace_cap: usize) -> (i64, DeterministicTrace) {
        let runtime = ResourceAccount::runtime(quota());
        let tenant = runtime.tenant_accounted(quota()).unwrap();
        let scheduler = Scheduler::new(&tenant, virtual_config(trace_cap)).unwrap();
        let handle = scheduler.handle();
        let m = test_module("TraceProbe");
        let pid = handle.spawn(&m, quota()).unwrap();
        let arm = m.handler("arm_timer").unwrap();
        let read = m.handler("read").unwrap();
        handle.send(pid, &arm, &[100, 10], 64).unwrap();
        if extra_tick {
            handle.send(pid, &arm, &[200, 20], 64).unwrap();
        }
        assert!(handle.wait_quiescent(Duration::from_secs(2)));
        handle.advance_time(Duration::from_millis(100)).unwrap();
        assert!(handle.wait_quiescent(Duration::from_secs(2)));
        handle.advance_time(Duration::from_millis(100)).unwrap();
        assert!(handle.wait_quiescent(Duration::from_secs(2)));
        let final_state = req_reply(
            handle
                .request(pid, &read, &[], 64, Duration::from_secs(1))
                .unwrap(),
        );
        let trace = handle.trace_snapshot().unwrap();
        handle.stop(pid).unwrap();
        drop((scheduler, handle, tenant));
        assert_eq!(runtime.used(), Resources::default());
        (final_state, trace)
    }

    let (s1, t1) = run_once(false, 64);
    let (s2, t2) = run_once(false, 64);
    assert_eq!(s1, 10);
    assert_eq!(s2, 10);
    assert_eq!(t1.verify_replay(&t2), Ok(()));

    // Divergent run must report an explicit replay error.
    let (s3, t3) = run_once(true, 64);
    assert_eq!(s3, 30);
    assert!(matches!(
        t1.verify_replay(&t3),
        Err(TraceReplayError::Diverged { .. } | TraceReplayError::LengthMismatch { .. })
    ));

    // Truncated trace must fail loudly instead of silently passing.
    let (_s4, t4) = run_once(false, 2);
    assert!(t4.is_truncated());
    assert!(matches!(
        t4.verify_replay(&t2),
        Err(TraceReplayError::IncompleteTrace {
            side: "expected",
            ..
        })
    ));
    assert!(matches!(
        t1.verify_replay(&t4),
        Err(TraceReplayError::IncompleteTrace { side: "replay", .. })
    ));
}
