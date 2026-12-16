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
