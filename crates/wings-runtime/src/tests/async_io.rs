//! Asynchronous host capability I/O: validation rejections never charge the
//! owner, and queued jobs observe exactly one completion at scheduler close.

use super::*;

fn io_quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    }
}

pub(crate) fn completion_module() -> ScalarModule {
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers.push(Handler {
        public: false,
        source_line: None,
        name: "IoDone".into(),
        kind: wings_abi::HandlerKind::Reply,
        parameters: vec![
            ("id".into(), ValueType::RequestId),
            ("status".into(), ValueType::Int),
            ("value".into(), ValueType::BytesRef),
        ],
        reply: None,
        source_parameters: None,
        context: Vec::new(),
        completion: Some(ValueType::BytesRef),
    });
    data.entries = {
        let mut entries = data.entries.to_vec();
        entries.push(unit as ScalarEntry);
        entries.into_boxed_slice()
    };
    module
}

fn io_scheduler(tenant: &ResourceAccount) -> Scheduler {
    Scheduler::new(
        tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap()
}

#[test]
fn submit_async_io_rejects_invalid_callbacks_and_ungranted_capabilities_without_charging() {
    let runtime = ResourceAccount::runtime(io_quota());
    let baseline = runtime.used();
    let tenant = runtime.tenant_accounted(io_quota()).unwrap();
    let scheduler = io_scheduler(&tenant);
    let handle = scheduler.handle();
    handle.register_async_capability(Arc::new(BlockingEcho));
    handle.grant_default_capability("io.echo");
    let module = completion_module();
    let actor = handle.spawn(&module, io_quota()).unwrap();
    let callback = module.handler("IoDone").unwrap();

    // Ungranted capability: unauthorized, nothing staged or charged.
    let err = handle
        .submit_async_io(
            actor,
            &callback,
            "io.echo",
            b"payload",
            Duration::from_secs(1),
            1024,
        )
        .unwrap_err();
    assert!(matches!(err, crate::HostcallError::Unauthorized(_)));
    assert_eq!(tenant.used().requests, 0);
    assert_eq!(tenant.used().messages, 0);

    let mut missing = completion_module();
    let requirements = &mut Arc::get_mut(&mut missing.inner)
        .unwrap()
        .manifest
        .capabilities;
    requirements.push(("io.echo".into(), false));
    assert!(handle.validate_capabilities(&missing).is_err());
    handle.grant_default_capability("io.missing");
    Arc::get_mut(&mut missing.inner)
        .unwrap()
        .manifest
        .capabilities = vec![("io.missing".into(), true)];
    assert!(handle.spawn(&missing, io_quota()).is_err());
    drop(missing);
    assert_eq!(tenant.used().requests, 0);

    // Non-completion handlers and wrong payload shapes are invalid callbacks.
    for name in ["Get", "Ack"] {
        let err = handle
            .submit_async_io(
                actor,
                &module.handler(name).unwrap(),
                "io.echo",
                b"payload",
                Duration::from_secs(1),
                1024,
            )
            .unwrap_err();
        assert!(
            matches!(err, crate::HostcallError::ExecutionFailed(_)),
            "{name}: {err}"
        );
        assert_eq!(tenant.used().requests, 0);
    }
    let err = handle
        .submit_async_io(
            actor,
            &callback,
            "io.echo",
            &[0u8; crate::MAX_HOSTCALL_PAYLOAD_BYTES + 1],
            Duration::from_secs(1),
            1024,
        )
        .unwrap_err();
    assert_eq!(err, crate::HostcallError::PayloadTooLarge);
    assert_eq!(tenant.used().requests, 0);
    assert_eq!(tenant.used().messages, 0);

    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn shutdown_completes_a_queued_async_job_exactly_once_without_leaking() {
    let runtime = ResourceAccount::runtime(io_quota());
    let baseline = runtime.used();
    let tenant = runtime.tenant_accounted(io_quota()).unwrap();
    let scheduler = io_scheduler(&tenant);
    let handle = scheduler.handle();
    handle.register_async_capability(Arc::new(BlockingEcho));
    handle.grant_default_capability("io.echo");
    let mut module = completion_module();
    Arc::get_mut(&mut module.inner)
        .unwrap()
        .manifest
        .capabilities
        .push(("io.echo".into(), true));
    let actor = handle.spawn(&module, io_quota()).unwrap();
    let callback = module.handler("IoDone").unwrap();

    let capability = handle
        .submit_async_io(
            actor,
            &callback,
            "io.echo",
            b"abc",
            Duration::from_secs(30),
            1024,
        )
        .unwrap();
    assert!(
        capability > 0,
        "request capability must be a positive encoding"
    );
    assert_eq!(tenant.used().requests, 1);

    // Shutdown cancels the actor: the driver completion (Cancelled) still
    // fires exactly once, and the owner-retired request drops it while
    // refunding the request slot and every reservation.
    drop((handle, scheduler));
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while tenant.used().requests != 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(tenant.used().requests, 0);
    assert_eq!(tenant.used().messages, 0);

    drop((module, tenant));
    assert_eq!(runtime.used(), baseline);
}

pub(crate) struct BlockingEcho;

impl crate::AsyncHostCapability for BlockingEcho {
    fn name(&self) -> &str {
        "io.echo"
    }

    fn execute(
        &self,
        context: &crate::HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<crate::HostcallResponse, crate::HostcallError> {
        // Stay inside the driver briefly so shutdown lands while the job is
        // running or queued, then cooperate with cancellation.
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(4));
            context.check_control()?;
        }
        context.respond(payload)
    }
}

#[test]
fn tcp_listen_subscribe_exceeds_request_table_capacity_without_pinning_slots() {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SUB_EVENTS: AtomicUsize = AtomicUsize::new(0);
    static SUB_DISCONNECTS: AtomicUsize = AtomicUsize::new(0);
    static LAST_REPLY: std::sync::Mutex<Option<Vec<u8>>> = std::sync::Mutex::new(None);

    unsafe fn read_bytes_arg(context: *mut wings_abi::ScalarContext, raw: i64) -> Option<Vec<u8>> {
        // SAFETY: Caller passes the runtime's valid `ScalarContext` for this invocation.
        let call = unsafe { (*context).heap_call }?;
        let len_args = [raw, 0, 0];
        let mut len: u64 = 0;
        // SAFETY: `context` is valid, `len_args` is a stack `[i64; 3]`, and `len` is writable.
        let status = unsafe {
            call(
                context,
                wings_abi::HEAP_BYTES_LEN,
                len_args.as_ptr() as usize as u64,
                &mut len,
            )
        };
        if status != STATUS_OK {
            return None;
        }
        let mut out = Vec::with_capacity(len as usize);
        for idx in 0..len {
            let args = [raw, idx as i64, 0];
            let mut byte: u64 = 0;
            // SAFETY: `context` is valid, `args` is a stack `[i64; 3]`, and `byte` is writable.
            let status = unsafe {
                call(
                    context,
                    wings_abi::HEAP_BYTE_AT,
                    args.as_ptr() as usize as u64,
                    &mut byte,
                )
            };
            if status != STATUS_OK {
                return None;
            }
            out.push(byte as u8);
        }
        Some(out)
    }

    unsafe extern "C" fn on_io_done(
        _state: i64,
        _a0: i64,
        _a1: i64,
        a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: `context` is the runtime's valid `ScalarContext` and `a2` is the `BytesRef` arg.
        let bytes = unsafe { read_bytes_arg(context, a2) };
        *LAST_REPLY.lock().unwrap() = bytes;
        STATUS_OK
    }

    unsafe extern "C" fn on_tcp_event(
        _state: i64,
        a0: i64,
        _a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: `context` is the runtime's valid `ScalarContext` and `a0` is the `BytesRef` frame.
        let frame = unsafe { read_bytes_arg(context, a0) };
        if let Some(frame) = frame {
            if frame.first() == Some(&1) {
                SUB_DISCONNECTS.fetch_add(1, Ordering::Relaxed);
            } else if frame.first() == Some(&0) {
                SUB_EVENTS.fetch_add(1, Ordering::Relaxed);
            }
        }
        STATUS_OK
    }

    SUB_EVENTS.store(0, Ordering::Relaxed);
    SUB_DISCONNECTS.store(0, Ordering::Relaxed);
    *LAST_REPLY.lock().unwrap() = None;

    let runtime = ResourceAccount::runtime(io_quota());
    let baseline = runtime.used();
    let tenant = runtime.tenant_accounted(io_quota()).unwrap();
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
    handle.grant_default_capability(crate::TCP_LISTEN_CAPABILITY);

    let mut module = completion_module();
    {
        let data = Arc::get_mut(&mut module.inner).unwrap();
        data.manifest.uses_heap = true;
        data.manifest
            .capabilities
            .push((crate::TCP_LISTEN_CAPABILITY.into(), true));
        let io_done_idx = data.manifest.handlers.len() - 1;
        let mut entries = data.entries.to_vec();
        entries[io_done_idx] = on_io_done as ScalarEntry;
        data.manifest.handlers.push(Handler {
            public: true,
            source_line: None,
            name: "TcpEvent".into(),
            kind: wings_abi::HandlerKind::Message,
            parameters: vec![("frame".into(), ValueType::BytesRef)],
            reply: None,
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        });
        entries.push(on_tcp_event as ScalarEntry);
        data.entries = entries.into_boxed_slice();
    }
    let actor = handle.spawn_with_heap(&module, io_quota(), 64).unwrap();
    let callback = module.handler("IoDone").unwrap();

    let await_reply = |handle: &SchedulerHandle, payload: &[u8]| -> Vec<u8> {
        *LAST_REPLY.lock().unwrap() = None;
        handle
            .submit_async_io(
                actor,
                &callback,
                crate::TCP_LISTEN_CAPABILITY,
                payload,
                Duration::from_secs(3),
                4096,
            )
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(reply) = LAST_REPLY.lock().unwrap().take() {
                return reply;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for io.tcp.listen reply"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    };

    // Bind listener.
    let mut bind = vec![1u8];
    bind.extend_from_slice(&(b"127.0.0.1:0".len() as u64).to_be_bytes());
    bind.extend_from_slice(b"127.0.0.1:0");
    let bound = await_reply(&handle, &bind);
    let listener = u64::from_be_bytes(bound[0..8].try_into().unwrap());
    let port = u16::from_be_bytes(bound[8..10].try_into().unwrap());

    // Open and subscribe 10 concurrent connections (2.5x the 4-slot request table).
    let mut clients = Vec::new();
    let mut conns = Vec::new();
    for _ in 0..10 {
        let mut stream = std::net::TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
        let mut accept = vec![2u8];
        accept.extend_from_slice(&listener.to_be_bytes());
        let accepted = await_reply(&handle, &accept);
        let conn = u64::from_be_bytes(accepted[0..8].try_into().unwrap());

        let mut sub = vec![crate::host::tcp_listen::OP_SUBSCRIBE];
        sub.extend_from_slice(&conn.to_be_bytes());
        sub.extend_from_slice(b"TcpEvent");
        let sub_reply = await_reply(&handle, &sub);
        assert_eq!(sub_reply[0], 0);

        stream.write_all(b"hi").unwrap();
        clients.push(stream);
        conns.push(conn);
    }

    // Wait for all 10 data frames to arrive and confirm zero request slots are pinned.
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while SUB_EVENTS.load(Ordering::Relaxed) < 10 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(SUB_EVENTS.load(Ordering::Relaxed), 10);
    assert_eq!(
        tenant.used().requests,
        0,
        "subscribed connections must not pin request slots"
    );

    // Drop all client sockets and verify all 10 disconnects are pushed.
    drop(clients);
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while SUB_DISCONNECTS.load(Ordering::Relaxed) < 10 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(SUB_DISCONNECTS.load(Ordering::Relaxed), 10);

    for conn in conns {
        let mut close = vec![7u8];
        close.extend_from_slice(&conn.to_be_bytes());
        let _ = await_reply(&handle, &close);
    }
    let mut close_l = vec![8u8];
    close_l.extend_from_slice(&listener.to_be_bytes());
    let _ = await_reply(&handle, &close_l);

    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn async_hostcall_context_delivers_on_ok_timeout_and_cancel_race_once() {
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    static CALLBACK_COUNT: AtomicUsize = AtomicUsize::new(0);
    static LAST_STATUS: AtomicI64 = AtomicI64::new(-1);
    static LAST_CONN_CTX: AtomicI64 = AtomicI64::new(-1);

    struct ControllableAsyncCap {
        gate: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl crate::AsyncHostCapability for ControllableAsyncCap {
        fn name(&self) -> &str {
            "io.gated"
        }

        fn execute(
            &self,
            context: &crate::HostcallContext<'_>,
            payload: &[u8],
        ) -> Result<crate::HostcallResponse, crate::HostcallError> {
            if payload == b"wait" {
                let (lock, cv) = &*self.gate;
                let mut open = lock.lock().unwrap();
                while !*open {
                    let (g, _) = cv.wait_timeout(open, Duration::from_millis(2)).unwrap();
                    open = g;
                    context.check_control()?;
                }
            } else if payload == b"sleep" {
                for _ in 0..80 {
                    std::thread::sleep(Duration::from_millis(5));
                    context.check_control()?;
                }
            }
            context.respond(b"ok")
        }
    }

    unsafe extern "C" fn submit_with_ctx(
        state: i64,
        a0: i64,
        a1: i64,
        a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // a0 = mode (0=fast ok, 1=timeout, 2=wait+cancel), a1 = conn_ctx, a2 = timeout_ms
        // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
        let Some(heap_call) = (unsafe { (*context).heap_call }) else {
            return STATUS_INVALID_CONTROL;
        };
        // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
        let Some(effect_call) = (unsafe { (*context).effect_call }) else {
            return STATUS_INVALID_CONTROL;
        };
        let cap_bytes = b"io.gated";
        let cap_scratch = [
            cap_bytes.as_ptr() as usize as i64,
            cap_bytes.len() as i64,
            0,
        ];
        let mut cap_ref = 0u64;
        // SAFETY: `context` is valid, `cap_scratch` points to static UTF-8 bytes, and `cap_ref` is writable.
        let status = unsafe {
            heap_call(
                context,
                wings_abi::HEAP_STRING_LITERAL,
                cap_scratch.as_ptr() as usize as u64,
                &mut cap_ref,
            )
        };
        if status != STATUS_OK {
            return status;
        }
        let body: &[u8] = match a0 {
            0 => b"fast",
            1 => b"sleep",
            _ => b"wait",
        };
        let body_scratch = [body.as_ptr() as usize as i64, body.len() as i64, 0];
        let mut body_ref = 0u64;
        // SAFETY: `context` is valid, `body_scratch` points to static bytes, and `body_ref` is writable.
        let status = unsafe {
            heap_call(
                context,
                wings_abi::HEAP_BYTES_LITERAL,
                body_scratch.as_ptr() as usize as u64,
                &mut body_ref,
            )
        };
        if status != STATUS_OK {
            return status;
        }
        let all_args = [cap_ref as i64, body_ref as i64, a1];
        let req = wings_abi::EffectRequest {
            operation: wings_abi::EFFECT_ASYNC_HOSTCALL,
            handler: 0,
            target: 0,
            arguments: all_args.as_ptr(),
            count: 3,
            context_count: 1,
            callback: 9, // IoDoneCtx (module() has 8 handlers: 0..=7, 8=SubmitCtx, 9=IoDoneCtx)
            timeout_ms: a2,
            list_mask: 0,
            bytes_mask: 0b10,
            string_mask: 0b01,
        };
        let mut req_id = 0i64;
        // SAFETY: `context` is valid and unaliased; `all_args`, `req`, and `req_id` live for the call.
        let status = unsafe { effect_call(context, &req, &mut req_id) };
        if status != STATUS_OK {
            return status;
        }
        if a0 == 2 {
            // Cancel immediately to race with normal completion.
            let cancel_req = wings_abi::EffectRequest {
                operation: wings_abi::EFFECT_CANCEL_REQUEST,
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
            let mut dummy = 0i64;
            // SAFETY: `context` is valid and unaliased; `cancel_req` and `dummy` live for the call.
            let cancel_status = unsafe { effect_call(context, &cancel_req, &mut dummy) };
            if cancel_status != STATUS_OK {
                return cancel_status;
            }
        }
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput { state, reply: 0 };
        }
        STATUS_OK
    }

    unsafe extern "C" fn on_io_done_ctx(
        state: i64,
        _a0: i64,
        a1: i64,
        _a2: i64,
        arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // SAFETY: `"IoDoneCtx"` has 4 parameters `(id, status, value, conn)`, so index 3 is in bounds.
        let conn_ctx = unsafe { *arguments.add(3) };
        LAST_STATUS.store(a1, Ordering::Release);
        LAST_CONN_CTX.store(conn_ctx, Ordering::Release);
        CALLBACK_COUNT.fetch_add(1, Ordering::AcqRel);
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput { state, reply: 0 };
        }
        STATUS_OK
    }

    CALLBACK_COUNT.store(0, Ordering::Release);
    LAST_STATUS.store(-1, Ordering::Release);
    LAST_CONN_CTX.store(-1, Ordering::Release);

    let runtime = ResourceAccount::runtime(io_quota());
    let baseline = runtime.used();
    let tenant = runtime.tenant_accounted(io_quota()).unwrap();
    let scheduler = io_scheduler(&tenant);
    let handle = scheduler.handle();
    let gate = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    handle.register_async_capability(Arc::new(ControllableAsyncCap { gate: gate.clone() }));
    handle.grant_default_capability("io.gated");

    let mut module = module();
    {
        let data = Arc::get_mut(&mut module.inner).unwrap();
        data.manifest.uses_heap = true;
        data.manifest.capabilities.push(("io.gated".into(), true));
        // Existing handlers in `module()`: 0=Bump, 1=Get, 2=Ack.
        // Add 3=SubmitCtx, 4=IoDoneCtx.
        data.manifest.handlers.push(Handler {
            public: true,
            source_line: None,
            name: "SubmitCtx".into(),
            kind: wings_abi::HandlerKind::Message,
            parameters: vec![
                ("mode".into(), ValueType::Int),
                ("conn".into(), ValueType::Int),
                ("timeout".into(), ValueType::Int),
            ],
            reply: None,
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        });
        data.manifest.handlers.push(Handler {
            public: false,
            source_line: None,
            name: "IoDoneCtx".into(),
            kind: wings_abi::HandlerKind::Reply,
            parameters: vec![
                ("id".into(), ValueType::RequestId),
                ("status".into(), ValueType::Int),
                ("value".into(), ValueType::BytesRef),
                ("conn".into(), ValueType::Int),
            ],
            reply: None,
            source_parameters: None,
            context: vec![ValueType::Int],
            completion: Some(ValueType::BytesRef),
        });
        let mut entries = data.entries.to_vec();
        entries.push(submit_with_ctx as ScalarEntry);
        entries.push(on_io_done_ctx as ScalarEntry);
        data.entries = entries.into_boxed_slice();
    }
    let actor = handle.spawn_with_heap(&module, io_quota(), 64).unwrap();
    let submit = module.handler("SubmitCtx").unwrap();

    let wait_callbacks = |expected: usize| {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while CALLBACK_COUNT.load(Ordering::Acquire) < expected
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(CALLBACK_COUNT.load(Ordering::Acquire), expected);
    };

    // 1. Success path preserves context.
    handle.send(actor, &submit, &[0, 101, 2000], 4096).unwrap();
    wait_callbacks(1);
    assert_eq!(LAST_STATUS.load(Ordering::Acquire), 0);
    assert_eq!(LAST_CONN_CTX.load(Ordering::Acquire), 101);

    // 2. Timeout path preserves context.
    handle.send(actor, &submit, &[1, 202, 30], 4096).unwrap();
    wait_callbacks(2);
    assert_eq!(LAST_STATUS.load(Ordering::Acquire), 1);
    assert_eq!(LAST_CONN_CTX.load(Ordering::Acquire), 202);

    // 3. Cancel racing with normal completion delivers context exactly once.
    handle.send(actor, &submit, &[2, 303, 2000], 4096).unwrap();
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    wait_callbacks(3);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        CALLBACK_COUNT.load(Ordering::Acquire),
        3,
        "cancel vs normal completion race must fire callback exactly once"
    );
    assert_eq!(LAST_CONN_CTX.load(Ordering::Acquire), 303);
    assert!(matches!(LAST_STATUS.load(Ordering::Acquire), 0 | 2));

    handle.stop(actor).unwrap();
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn outbound_tcp_requires_explicit_policy_and_narrows_per_module_immutably() {
    let runtime = ResourceAccount::runtime(io_quota());
    let baseline = runtime.used();
    let tenant = runtime.tenant_accounted(io_quota()).unwrap();
    let scheduler = io_scheduler(&tenant);
    let handle = scheduler.handle();
    handle.grant_default_capability(crate::TCP_IO_CAPABILITY);

    let mut tcp_module = completion_module();
    Arc::get_mut(&mut tcp_module.inner)
        .unwrap()
        .manifest
        .capabilities
        .push((crate::TCP_IO_CAPABILITY.into(), true));

    // Missing outbound policy fails validate_capabilities and spawn.
    let err = handle.validate_capabilities(&tcp_module).unwrap_err();
    assert!(err.contains("--tcp-allow"), "unexpected error: {err}");
    assert!(handle.spawn(&tcp_module, io_quota()).is_err());

    // Configure deployment ceiling: immutable once set.
    let ceiling = crate::OutboundTcpPolicy::parse_spec("127.0.0.1:443,127.0.0.1:8443").unwrap();
    handle.set_outbound_tcp_policy(ceiling).unwrap();
    assert!(
        handle
            .set_outbound_tcp_policy(crate::OutboundTcpPolicy::allow_all())
            .is_err()
    );

    // Narrow per-module policy to only 127.0.0.1:443.
    handle
        .set_actor_policy(
            &tcp_module,
            crate::ActorSpawnPolicy {
                heap_records: None,
                limits: None,
                outbound_tcp_policy: Some(
                    crate::OutboundTcpPolicy::parse_spec("127.0.0.1:443").unwrap(),
                ),
            },
        )
        .unwrap();
    handle.validate_capabilities(&tcp_module).unwrap();
    let actor = handle.spawn_with_heap(&tcp_module, io_quota(), 64).unwrap();
    let callback = tcp_module.handler("IoDone").unwrap();

    // Dialing 127.0.0.1:8443 (allowed by ceiling, denied by narrowed module policy) must be blocked.
    let endpoint = "127.0.0.1:8443";
    let mut payload = vec![0u8, 1u8]; // lane 0, CONNECT
    payload.extend_from_slice(&(endpoint.len() as u64).to_be_bytes());
    payload.extend_from_slice(endpoint.as_bytes());
    payload.push(b'x');
    handle
        .submit_async_io(
            actor,
            &callback,
            crate::TCP_IO_CAPABILITY,
            &payload,
            Duration::from_secs(2),
            1024,
        )
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while handle.metrics().outbound_tcp_denied == 0 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(handle.metrics().outbound_tcp_denied, 1);

    handle.stop(actor).unwrap();
    drop((handle, scheduler, tcp_module, tenant));
    assert_eq!(runtime.used(), baseline);
}
