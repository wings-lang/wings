use super::*;
use std::time::Instant;

fn quota() -> Resources {
    Resources {
        bytes: 128 << 20,
        processes: 16,
        messages: 128,
        requests: 64,
    }
}

fn fixture(workers: usize, capacity: usize) -> (ResourceAccount, ResourceAccount, Scheduler) {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers,
            capacity,
            requests: 4,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    (runtime, tenant, scheduler)
}

fn reply(mut request: IngressRequest) -> RequestOutcome {
    request.wait(Duration::from_secs(5)).unwrap().unwrap()
}

fn wait_until(condition: impl FnMut() -> bool) {
    wait_until_or_report(condition, String::new);
}

/// Like `wait_until`, but on deadline panics with `report()` so CI failures
/// carry scheduler state instead of a bare assertion.
fn wait_until_or_report(condition: impl FnMut() -> bool, report: impl FnOnce() -> String) {
    wait_until_deadline_or_report(Duration::from_secs(5), condition, report)
}

/// Shared CI runners are heavily oversubscribed: a preempted spinner can
/// need far longer than five seconds to accumulate a second yield behind
/// sibling test load, even though nothing is stuck. Tests whose semantics
/// are identity/cleanup rather than a five-second timing contract use this
/// longer deadline.
fn wait_until_deadline_or_report(
    timeout: Duration,
    mut condition: impl FnMut() -> bool,
    report: impl FnOnce() -> String,
) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        if Instant::now() >= deadline {
            panic!("scheduler progress deadline: {}", report());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

unsafe extern "C" fn spin(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    loop {
        // SAFETY: `context` is the runtime's valid `ScalarContext` for this handler invocation.
        let status = unsafe { checkpoint(context) };
        if status != STATUS_OK {
            return status;
        }
    }
}

fn spinning_module() -> ScalarModule {
    let fixture = module();
    let mut manifest = fixture.manifest().clone();
    manifest.handlers.push(Handler {
        public: true,
        source_line: None,
        name: "Spin".into(),
        kind: wings_abi::HandlerKind::Message,
        parameters: vec![],
        reply: None,
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    });
    let mut entries = fixture.inner.entries.to_vec();
    entries.push(spin);
    ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest,
            initializer: initialize,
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

fn request_events_fixture() -> ScalarModule {
    use wings_abi::{EFFECT_CANCEL_REQUEST, EFFECT_REQUEST, EFFECT_SELF_PID, EffectRequest};

    fn empty_effect(
        operation: u32,
        handler: u32,
        target: i64,
        callback: u32,
        timeout_ms: i64,
    ) -> EffectRequest {
        EffectRequest {
            operation,
            handler,
            target,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            callback,
            timeout_ms,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        }
    }

    unsafe extern "C" fn req_identity(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        let request = empty_effect(EFFECT_SELF_PID, 0, 0, 0, 0);
        let mut reply = 0i64;
        // SAFETY: Runtime passes a valid `ScalarContext` with `effect_call`; `reply` is disjoint from `context`.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &request, &mut reply) };
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { (*context).output = ScalarOutput { state, reply } };
        status
    }

    unsafe extern "C" fn req_begin(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        for _ in 0..2 {
            // SAFETY: `context` is the runtime's valid `ScalarContext` for this invocation.
            let status = unsafe { checkpoint(context) };
            if status != STATUS_OK {
                return status;
            }
        }
        // SAFETY: Handler 3 (`req_begin`) takes 3 `Int` parameters `(target, timeout, mode)`.
        let (arg_target, arg_timeout) = unsafe { (*arguments, *arguments.add(1)) };
        let request = empty_effect(EFFECT_REQUEST, 2, arg_target, 8, arg_timeout);
        let mut id = 0;
        // SAFETY: `context` is valid with `effect_call` set; `request` and `id` live for the call.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &request, &mut id) };
        if status != STATUS_OK {
            return status;
        }
        // SAFETY: Handler 3 takes 3 `Int` parameters, so `arguments.add(2)` is in bounds.
        let mode = unsafe { *arguments.add(2) };
        if mode == 1 {
            let request = empty_effect(EFFECT_CANCEL_REQUEST, 0, id, 0, 0);
            // SAFETY: `context` is valid with `effect_call` set; `request` and `id` live for the call.
            let status = unsafe { ((*context).effect_call.unwrap())(context, &request, &mut id) };
            if status != STATUS_OK {
                return status;
            }
        }
        if mode == 2 {
            return STATUS_DIVISION_BY_ZERO;
        }
        if mode >= 3 {
            // SAFETY: `context` is the runtime's valid `ScalarContext` for this invocation.
            let status = unsafe { checkpoint(context) };
            if status != STATUS_OK {
                return status;
            }
            let target = if mode == 3 { id } else { arg_target };
            let request = empty_effect(EFFECT_CANCEL_REQUEST, 0, target, 0, 0);
            // SAFETY: `context` is valid with `effect_call` set; `request` and `id` live for the call.
            let status = unsafe { ((*context).effect_call.unwrap())(context, &request, &mut id) };
            if status != STATUS_OK {
                return status;
            }
        }
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state: state + 9,
                reply: id,
            };
        }
        STATUS_OK
    }

    unsafe extern "C" fn req_done(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: `context` is writable and reply handler `"Done"` receives 3 words `(id, status, value)`.
        unsafe {
            (*context).output = ScalarOutput {
                state: *arguments.add(1) * 100 + *arguments.add(2),
                reply: 0,
            };
        }
        STATUS_OK
    }

    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.entries[3] = req_begin;
    data.manifest.handlers[3].parameters = vec![
        ("target".into(), ValueType::Int),
        ("timeout".into(), ValueType::Int),
        ("mode".into(), ValueType::Int),
    ];
    data.manifest.handlers[3].kind = wings_abi::HandlerKind::Request;
    data.manifest.handlers[3].reply = Some(ValueType::Int);
    data.entries[4] = req_identity;
    data.manifest.handlers[4].kind = wings_abi::HandlerKind::Request;
    data.manifest.handlers[4].reply = Some(ValueType::Int);
    data.manifest.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "Done".into(),
        kind: wings_abi::HandlerKind::Reply,
        parameters: vec![
            ("id".into(), ValueType::RequestId),
            ("status".into(), ValueType::Int),
            ("value".into(), ValueType::Int),
        ],
        reply: None,
        source_parameters: None,
        context: Vec::new(),
        completion: Some(ValueType::Int),
    });
    let mut entries = data.entries.to_vec();
    entries.push(req_done);
    data.entries = entries.into_boxed_slice();
    data.manifest.validate().unwrap();
    module
}

fn supervisor_fixture(capacity: usize) -> (ResourceAccount, ResourceAccount, SchedulerSupervisor) {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let supervisor = SchedulerSupervisor::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity,
            requests: capacity.max(4),
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    (runtime, tenant, supervisor)
}

fn supervisor_event(supervisor: &mut SchedulerSupervisor) -> SchedulerSupervisorEvent {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = supervisor.poll() {
            return event;
        }
        assert!(
            Instant::now() < deadline,
            "supervision termination deadline"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

mod admission;
mod execution;
mod outcomes;
mod supervision;
