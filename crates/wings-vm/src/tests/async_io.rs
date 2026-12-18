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

fn completion_module() -> ScalarModule {
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.handlers.push(Handler {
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
        completion: None,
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
    let vm = ResourceAccount::vm(io_quota());
    let baseline = vm.used();
    let tenant = vm.tenant_accounted(io_quota()).unwrap();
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
    assert_eq!(vm.used(), baseline);
}

#[test]
fn shutdown_completes_a_queued_async_job_exactly_once_without_leaking() {
    let vm = ResourceAccount::vm(io_quota());
    let baseline = vm.used();
    let tenant = vm.tenant_accounted(io_quota()).unwrap();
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
    assert_eq!(vm.used(), baseline);
}

struct BlockingEcho;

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
        let call = unsafe { (*context).heap_call }?;
        let len_args = [raw, 0, 0];
        let mut len: u64 = 0;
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
        if let Some(frame) = unsafe { read_bytes_arg(context, a0) } {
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

    let vm = ResourceAccount::vm(io_quota());
    let baseline = vm.used();
    let tenant = vm.tenant_accounted(io_quota()).unwrap();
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

        let mut sub = vec![crate::tcp_listen::OP_SUBSCRIBE];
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
    assert_eq!(vm.used(), baseline);
}
