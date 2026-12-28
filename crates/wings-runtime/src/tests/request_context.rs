use super::*;
use std::time::Instant;
use wings_abi::{
    EFFECT_CANCEL_REQUEST, EFFECT_REQUEST, EFFECT_SELF_PID, EffectRequest, HEAP_BYTES_LITERAL,
    HEAP_STRING_LEN, HEAP_STRING_LITERAL, HandlerKind, STATUS_REQUEST_REJECTED,
};

fn quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    }
}

fn req_reply(mut ticket: IngressRequest) -> i64 {
    match ticket.wait(Duration::from_secs(3)).unwrap().unwrap() {
        RequestOutcome::Reply(val) => val,
        other => panic!("expected scalar reply, got {other:?}"),
    }
}

fn wait_state(handle: &SchedulerHandle, pid: SchedulerPid, get: &HandlerId, expected: i64) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let mut ticket = handle
            .request(pid, get, &[], 32, Duration::from_secs(1))
            .unwrap();
        if matches!(
            ticket.wait(Duration::from_secs(1)),
            Ok(Some(RequestOutcome::Reply(val))) if val == expected
        ) {
            return;
        }
        assert!(Instant::now() < deadline, "state did not reach {expected}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn host_send_and_request_reject_reply_and_down_system_handlers() {
    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "Done".into(),
        kind: HandlerKind::Reply,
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
    data.manifest.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "Down".into(),
        kind: HandlerKind::Down,
        parameters: vec![
            ("pid".into(), ValueType::Pid),
            ("reason".into(), ValueType::Int),
        ],
        reply: None,
        source_parameters: None,
        context: Vec::new(),
        completion: None,
    });
    let mut entries = data.entries.to_vec();
    entries.push(initialize);
    entries.push(initialize);
    data.entries = entries.into_boxed_slice();
    data.manifest.validate().unwrap();

    let pid = handle.spawn(&module, quota()).unwrap();
    let done = module.handler("Done").unwrap();
    let down = module.handler("Down").unwrap();
    assert!(handle.send(pid, &done, &[1, 0, 0], 32).is_err());
    assert!(
        handle
            .request(pid, &done, &[1, 0, 0], 32, Duration::from_secs(1))
            .is_err()
    );
    assert!(handle.send(pid, &down, &[1, 0], 32).is_err());
    assert!(
        handle
            .request(pid, &down, &[1, 0], 32, Duration::from_secs(1))
            .is_err()
    );
    handle.stop(pid).unwrap();
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn reply_context_delivers_string_bytes_int_bool_pid_and_refunds_on_caller_exit() {
    unsafe extern "C" fn ask_with_ctx(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Handler 3 takes 1 `Int` parameter (`target`).
        let target = unsafe { *arguments };
        // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
        let Some(heap_call) = (unsafe { (*context).heap_call }) else {
            return STATUS_INVALID_CONTROL;
        };
        let tag_bytes = b"ctx-tag";
        let tag_scratch = [
            tag_bytes.as_ptr() as usize as i64,
            tag_bytes.len() as i64,
            0,
        ];
        let mut tag_ref = 0u64;
        // SAFETY: `context` is valid, `tag_scratch` points to static UTF-8 bytes, and `tag_ref` is writable.
        let status = unsafe {
            heap_call(
                context,
                HEAP_STRING_LITERAL,
                tag_scratch.as_ptr() as usize as u64,
                &mut tag_ref,
            )
        };
        if status != STATUS_OK {
            return status;
        }
        let raw_bytes = b"raw12";
        let raw_scratch = [
            raw_bytes.as_ptr() as usize as i64,
            raw_bytes.len() as i64,
            0,
        ];
        let mut raw_ref = 0u64;
        // SAFETY: `context` is valid, `raw_scratch` points to static bytes, and `raw_ref` is writable.
        let status = unsafe {
            heap_call(
                context,
                HEAP_BYTES_LITERAL,
                raw_scratch.as_ptr() as usize as u64,
                &mut raw_ref,
            )
        };
        if status != STATUS_OK {
            return status;
        }
        let mut self_pid = 0i64;
        let self_req = EffectRequest {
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
        // SAFETY: `context` is valid with `effect_call` set; `self_req` and `self_pid` live for the call.
        let status =
            unsafe { ((*context).effect_call.unwrap())(context, &self_req, &mut self_pid) };
        if status != STATUS_OK {
            return status;
        }
        let all_args = [5i64, tag_ref as i64, raw_ref as i64, 11i64, 1i64, self_pid];
        let req = EffectRequest {
            operation: EFFECT_REQUEST,
            handler: 1,
            target,
            arguments: all_args.as_ptr(),
            count: 6,
            context_count: 5,
            callback: 8,
            timeout_ms: 5000,
            list_mask: 0,
            bytes_mask: 1u64 << 2,
            string_mask: 1u64 << 1,
        };
        let mut req_id = 0i64;
        // SAFETY: `context` is valid with `effect_call` set; `all_args`, `req`, and `req_id` live for the call.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut req_id) };
        if status != STATUS_OK {
            return status;
        }
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: req_id,
            }
        };
        STATUS_OK
    }

    unsafe extern "C" fn on_done_ctx(
        _state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Reply handler `"Done"` declares 8 parameters (indices 0..=7).
        let (status_val, reply_val, tag_ref, num, flag, origin) = unsafe {
            (
                *arguments.add(1),
                *arguments.add(2),
                *arguments.add(3),
                *arguments.add(5),
                *arguments.add(6),
                *arguments.add(7),
            )
        };
        let scratch = [tag_ref, 0, 0];
        let mut tag_len = 0u64;
        // SAFETY: `context` is valid with `heap_call` set, `scratch` is `[i64; 3]`, and `tag_len` is writable.
        let status = unsafe {
            ((*context).heap_call.unwrap())(
                context,
                HEAP_STRING_LEN,
                scratch.as_ptr() as usize as u64,
                &mut tag_len,
            )
        };
        if status != STATUS_OK {
            return status;
        }
        let combined = if status_val == 0 && flag == 1 && origin > 0 {
            reply_val * 1000 + (tag_len as i64) * 100 + num
        } else {
            -1
        };
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state: combined,
                reply: 0,
            }
        };
        STATUS_OK
    }

    unsafe extern "C" fn self_pid_entry(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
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
        let mut me = 0i64;
        // SAFETY: `context` is valid with `effect_call` set; `req` and `me` live for the call.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut me) };
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { (*context).output = ScalarOutput { state, reply: me } };
        status
    }

    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.uses_heap = true;
    data.entries[3] = ask_with_ctx;
    data.manifest.handlers[3].kind = HandlerKind::Request;
    data.manifest.handlers[3].parameters = vec![("target".into(), ValueType::Int)];
    data.manifest.handlers[3].reply = Some(ValueType::Int);
    data.entries[4] = self_pid_entry;
    data.manifest.handlers[4].kind = HandlerKind::Request;
    data.manifest.handlers[4].reply = Some(ValueType::Int);
    data.manifest.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "Done".into(),
        kind: HandlerKind::Reply,
        parameters: vec![
            ("id".into(), ValueType::RequestId),
            ("status".into(), ValueType::Int),
            ("value".into(), ValueType::Int),
            ("tag".into(), ValueType::StringRef),
            ("raw".into(), ValueType::BytesRef),
            ("num".into(), ValueType::Int),
            ("flag".into(), ValueType::Bool),
            ("origin".into(), ValueType::Pid),
        ],
        reply: None,
        source_parameters: None,
        context: vec![
            ValueType::StringRef,
            ValueType::BytesRef,
            ValueType::Int,
            ValueType::Bool,
            ValueType::Pid,
        ],
        completion: Some(ValueType::Int),
    });
    let mut entries = data.entries.to_vec();
    entries.push(on_done_ctx);
    data.entries = entries.into_boxed_slice();
    data.manifest.validate().unwrap();

    let owner = handle.spawn(&module, quota()).unwrap();
    let target = handle.spawn(&module, quota()).unwrap();
    let get = module.handler("Get").unwrap();
    let ask = module.handler("Ack").unwrap();
    let who = module.handler("Fail").unwrap();
    let target_cap = req_reply(
        handle
            .request(target, &who, &[], 32, Duration::from_secs(2))
            .unwrap(),
    );
    let _ = req_reply(
        handle
            .request(owner, &ask, &[target_cap], 64, Duration::from_secs(2))
            .unwrap(),
    );
    wait_state(&handle, owner, &get, 5711);

    let owner2 = handle.spawn(&module, quota()).unwrap();
    let _ = req_reply(
        handle
            .request(owner2, &ask, &[target_cap], 64, Duration::from_secs(2))
            .unwrap(),
    );
    handle.stop(owner2).unwrap();
    handle.stop(owner).unwrap();
    handle.stop(target).unwrap();
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn idempotent_cancel_and_stale_generation_rejection_across_slot_reuse() {
    unsafe extern "C" fn cancel_id(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Handler 5 takes 1 `Int` parameter (`id`).
        let target = unsafe { *arguments };
        let req = EffectRequest {
            operation: EFFECT_CANCEL_REQUEST,
            handler: 0,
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
        let mut out = 0i64;
        // SAFETY: `context` is valid with `effect_call` set; `req` and `out` live for the call.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut out) };
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: i64::from(status),
            }
        };
        if status == STATUS_REQUEST_REJECTED {
            STATUS_OK
        } else {
            status
        }
    }

    unsafe extern "C" fn send_req(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: Handler 3 takes 1 `Int` parameter (`target`).
        let target = unsafe { *arguments };
        let req = EffectRequest {
            operation: EFFECT_REQUEST,
            handler: 2,
            target,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            callback: 8,
            timeout_ms: 5000,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut id = 0i64;
        // SAFETY: `context` is valid with `effect_call` set; `req` and `id` live for the call.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut id) };
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { (*context).output = ScalarOutput { state, reply: id } };
        status
    }

    unsafe extern "C" fn self_pid_entry(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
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
        let mut me = 0i64;
        // SAFETY: `context` is valid with `effect_call` set; `req` and `me` live for the call.
        let status = unsafe { ((*context).effect_call.unwrap())(context, &req, &mut me) };
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { (*context).output = ScalarOutput { state, reply: me } };
        status
    }

    unsafe extern "C" fn count_done(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state: state + 1,
                reply: 0,
            }
        };
        STATUS_OK
    }

    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.entries[3] = send_req;
    data.manifest.handlers[3].kind = HandlerKind::Request;
    data.manifest.handlers[3].parameters = vec![("target".into(), ValueType::Int)];
    data.manifest.handlers[3].reply = Some(ValueType::Int);
    data.entries[4] = self_pid_entry;
    data.manifest.handlers[4].kind = HandlerKind::Request;
    data.manifest.handlers[4].reply = Some(ValueType::Int);
    data.entries[5] = cancel_id;
    data.manifest.handlers[5].kind = HandlerKind::Request;
    data.manifest.handlers[5].parameters = vec![("id".into(), ValueType::Int)];
    data.manifest.handlers[5].reply = Some(ValueType::Int);
    data.manifest.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "Done".into(),
        kind: HandlerKind::Reply,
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
    entries.push(count_done);
    data.entries = entries.into_boxed_slice();
    data.manifest.validate().unwrap();

    let owner = handle.spawn(&module, quota()).unwrap();
    let target = handle.spawn(&module, quota()).unwrap();
    let get = module.handler("Get").unwrap();
    let ask = module.handler("Ack").unwrap();
    let who = module.handler("Fail").unwrap();
    let cancel = module.handler("FailRequest").unwrap();
    let target_cap = req_reply(
        handle
            .request(target, &who, &[], 32, Duration::from_secs(2))
            .unwrap(),
    );

    let id1 = req_reply(
        handle
            .request(owner, &ask, &[target_cap], 32, Duration::from_secs(2))
            .unwrap(),
    );
    wait_state(&handle, owner, &get, 1);
    for _ in 0..2 {
        let status = req_reply(
            handle
                .request(owner, &cancel, &[id1], 32, Duration::from_secs(2))
                .unwrap(),
        );
        assert_eq!(status, i64::from(STATUS_OK));
    }

    let id2 = req_reply(
        handle
            .request(owner, &ask, &[target_cap], 32, Duration::from_secs(2))
            .unwrap(),
    );
    assert_ne!(id1, id2);
    wait_state(&handle, owner, &get, 2);
    let stale_status = req_reply(
        handle
            .request(owner, &cancel, &[id1], 32, Duration::from_secs(2))
            .unwrap(),
    );
    assert_eq!(stale_status, i64::from(STATUS_REQUEST_REJECTED));

    handle.stop(owner).unwrap();
    handle.stop(target).unwrap();
    drop((scheduler, handle, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
