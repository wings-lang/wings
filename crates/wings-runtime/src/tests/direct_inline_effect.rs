//! Coverage for the direct-execution inline effect fast path.
//!
//! A handler whose direct metadata marks `uses_inline_effects` runs through the
//! prepared-direct context (`effect_call = direct_inline_effect`) instead of the
//! suspended scheduler path, so its `effect_call` reaches `try_effect` and the
//! inline send/spawn branches.

use crate::*;
use std::sync::Arc;
use std::time::Duration;
use wings_abi::{
    EFFECT_SELF_PID, EFFECT_SEND, EFFECT_SEND_ACTOR, EFFECT_SEND_SELF, EFFECT_SPAWN_ACTOR,
    EFFECT_SPAWN_SELF, EffectRequest, HandlerKind, STATUS_INVALID_CONTROL, STATUS_OK,
    STATUS_SEND_REJECTED, STATUS_SPAWN_REJECTED, ScalarContext, ScalarEntry, ScalarOutput,
    ValueType,
};
use wings_artifact::Handler;

fn quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    }
}

fn effect_call(
    context: *mut ScalarContext,
    operation: u32,
    handler: u32,
    target: i64,
    arguments: &[i64],
) -> (u32, i64) {
    // SAFETY: Caller passes the runtime's valid `ScalarContext` for this invocation.
    let Some(effect_call) = (unsafe { (*context).effect_call }) else {
        return (STATUS_INVALID_CONTROL, 0);
    };
    let request = EffectRequest {
        operation,
        handler,
        target,
        arguments: arguments.as_ptr(),
        count: arguments.len(),
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 0,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut output = 0i64;
    // SAFETY: `context` is valid and unaliased; `request` and `output` live for the call.
    let status = unsafe { effect_call(context, &request, &mut output) };
    (status, output)
}

fn finish(context: *mut ScalarContext, state: i64, reply: i64) -> u32 {
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { (*context).output = ScalarOutput { state, reply } };
    STATUS_OK
}

unsafe extern "C" fn self_pid_entry(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let (status, output) = effect_call(context, EFFECT_SELF_PID, 0, 0, &[]);
    finish(
        context,
        state,
        if status == STATUS_OK {
            output
        } else {
            -i64::from(status)
        },
    )
}

unsafe extern "C" fn send_self_entry(
    state: i64,
    a0: i64,
    a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let arguments = [a1];
    let (status, _) = effect_call(context, EFFECT_SEND_SELF, a0 as u32, 0, &arguments);
    finish(context, state, i64::from(status))
}

unsafe extern "C" fn send_entry(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let arguments = [a2];
    let (status, _) = effect_call(context, EFFECT_SEND, a1 as u32, a0, &arguments);
    finish(context, state, i64::from(status))
}

unsafe extern "C" fn send_actor_entry(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let arguments = [a2];
    let (status, _) = effect_call(context, EFFECT_SEND_ACTOR, a1 as u32, a0, &arguments);
    finish(context, state, i64::from(status))
}

unsafe extern "C" fn spawn_self_entry(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let (status, output) = effect_call(context, EFFECT_SPAWN_SELF, 0, 0, &[]);
    finish(
        context,
        state,
        if status == STATUS_OK {
            output
        } else {
            -i64::from(status)
        },
    )
}

unsafe extern "C" fn spawn_actor_entry(
    state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let (status, output) = effect_call(context, EFFECT_SPAWN_ACTOR, a0 as u32, 0, &[]);
    finish(
        context,
        state,
        if status == STATUS_OK {
            output
        } else {
            -i64::from(status)
        },
    )
}

unsafe extern "C" fn spawn_self_args_entry(
    state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut ScalarContext,
) -> u32 {
    let arguments = [a0];
    let (status, _) = effect_call(context, EFFECT_SPAWN_SELF, 0, 0, &arguments);
    finish(context, state, i64::from(status))
}

fn handler(name: &str, parameters: Vec<(&str, ValueType)>, reply: Option<ValueType>) -> Handler {
    Handler {
        name: name.into(),
        public: true,
        source_line: None,
        kind: if reply.is_some() {
            HandlerKind::Request
        } else {
            HandlerKind::Message
        },
        parameters: parameters
            .into_iter()
            .map(|(name, ty)| (name.into(), ty))
            .collect(),
        reply,
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    }
}

fn with_inline_direct_handlers() -> ScalarModule {
    let mut module = crate::tests::module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    let first = data.manifest.handlers.len();
    data.manifest
        .handlers
        .push(handler("SelfPid", vec![], Some(ValueType::Int)));
    data.manifest.handlers.push(handler(
        "SendSelf",
        vec![("handler", ValueType::Int), ("value", ValueType::Int)],
        Some(ValueType::Int),
    ));
    data.manifest.handlers.push(handler(
        "Send",
        vec![
            ("target", ValueType::Int),
            ("handler", ValueType::Int),
            ("value", ValueType::Int),
        ],
        Some(ValueType::Int),
    ));
    data.manifest.handlers.push(handler(
        "SendActor",
        vec![
            ("target", ValueType::Int),
            ("handler", ValueType::Int),
            ("value", ValueType::Int),
        ],
        Some(ValueType::Int),
    ));
    data.manifest
        .handlers
        .push(handler("SpawnSelf", vec![], Some(ValueType::Int)));
    data.manifest.handlers.push(handler(
        "SpawnActor",
        vec![("actor", ValueType::Int)],
        Some(ValueType::Int),
    ));
    data.manifest.handlers.push(handler(
        "SpawnSelfArgs",
        vec![("value", ValueType::Int)],
        Some(ValueType::Int),
    ));
    let mut entries = data.entries.to_vec();
    entries.push(self_pid_entry as ScalarEntry);
    entries.push(send_self_entry as ScalarEntry);
    entries.push(send_entry as ScalarEntry);
    entries.push(send_actor_entry as ScalarEntry);
    entries.push(spawn_self_entry as ScalarEntry);
    entries.push(spawn_actor_entry as ScalarEntry);
    entries.push(spawn_self_args_entry as ScalarEntry);
    data.entries = entries.into_boxed_slice();
    data.manifest.validate().unwrap();
    let mut meta = vec![crate::module::DirectHandlerMeta::default(); data.entries.len()];
    for slot in meta.iter_mut().skip(first) {
        *slot = crate::module::DirectHandlerMeta {
            base_steps: 8,
            flags: 1u64 << 33,
        };
    }
    data.direct_meta = meta.into_boxed_slice();
    data.direct_entries = vec![None; data.entries.len()].into_boxed_slice();
    module
}

fn wait_reply(mut ticket: IngressRequest) -> RequestOutcome {
    ticket.wait(Duration::from_secs(3)).unwrap().unwrap()
}

fn reply_value(
    handle: &SchedulerHandle,
    pid: SchedulerPid,
    handler: &HandlerId,
    args: &[i64],
) -> i64 {
    match wait_reply(
        handle
            .request(pid, handler, args, 64, Duration::from_secs(2))
            .unwrap(),
    ) {
        RequestOutcome::Reply(value) => value,
        other => panic!("expected reply, got {other:?}"),
    }
}

#[test]
fn direct_inline_send_self_and_send_deliver_messages() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = with_inline_direct_handlers();
    handle
        .register_modules(std::slice::from_ref(&module))
        .unwrap();
    let pid = handle.spawn(&module, quota()).unwrap();
    let get = module.handler("Get").unwrap();
    let self_pid = module.handler("SelfPid").unwrap();
    let send_self = module.handler("SendSelf").unwrap();
    let send = module.handler("Send").unwrap();
    let send_actor = module.handler("SendActor").unwrap();

    assert_eq!(
        reply_value(&handle, pid, &send_self, &[0, 5]),
        STATUS_OK as i64
    );
    assert_eq!(reply_value(&handle, pid, &get, &[]), 5);

    let capability = reply_value(&handle, pid, &self_pid, &[]);
    assert!(capability > 0);
    assert_eq!(
        reply_value(&handle, pid, &send, &[capability, 0, 7]),
        STATUS_OK as i64
    );
    assert_eq!(reply_value(&handle, pid, &get, &[]), 12);
    assert_eq!(
        reply_value(&handle, pid, &send_actor, &[capability, 0, 3]),
        STATUS_OK as i64
    );
    assert_eq!(reply_value(&handle, pid, &get, &[]), 15);

    // Rejections keep the state and report the send status.
    assert_eq!(
        reply_value(&handle, pid, &send, &[0, 0, 1]),
        STATUS_SEND_REJECTED as i64
    );
    assert_eq!(
        reply_value(&handle, pid, &send_self, &[999, 1]),
        STATUS_SEND_REJECTED as i64
    );
    assert_eq!(
        reply_value(&handle, pid, &send_actor, &[capability, 9 << 16, 1]),
        STATUS_SEND_REJECTED as i64
    );
    assert_eq!(reply_value(&handle, pid, &get, &[]), 15);
}

#[test]
fn direct_inline_spawn_self_and_actor_paths() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 16,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = with_inline_direct_handlers();
    handle
        .register_modules(std::slice::from_ref(&module))
        .unwrap();
    let pid = handle.spawn(&module, quota()).unwrap();
    let spawn_self = module.handler("SpawnSelf").unwrap();
    let spawn_actor = module.handler("SpawnActor").unwrap();

    let capability = reply_value(&handle, pid, &spawn_self, &[]);
    assert!(capability > 0);
    assert!(pid.decode_peer(capability).is_some());

    let capability = reply_value(&handle, pid, &spawn_actor, &[0]);
    assert!(capability > 0);

    assert_eq!(
        reply_value(&handle, pid, &spawn_actor, &[9]),
        -(STATUS_SPAWN_REJECTED as i64)
    );
    let spawn_self_args = module.handler("SpawnSelfArgs").unwrap();
    assert_eq!(
        reply_value(&handle, pid, &spawn_self_args, &[1]),
        STATUS_INVALID_CONTROL as i64
    );
}
