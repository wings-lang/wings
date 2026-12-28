//! Per-request cooperative cancellation for generic asynchronous host capabilities.

use super::*;

fn io_quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    }
}

#[test]
fn per_request_async_cancellation_skips_queued_exits_running_and_refunds() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static STARTED: AtomicUsize = AtomicUsize::new(0);
    static CANCELLED_INSIDE: AtomicUsize = AtomicUsize::new(0);
    static CALLBACKS: AtomicUsize = AtomicUsize::new(0);
    static LAST_REQ_IDS: std::sync::Mutex<Vec<i64>> = std::sync::Mutex::new(Vec::new());
    static B_DONE: AtomicUsize = AtomicUsize::new(0);

    struct CooperativeSlowCap {
        started_notify: std::sync::Arc<(std::sync::Mutex<usize>, std::sync::Condvar)>,
    }

    impl crate::AsyncHostCapability for CooperativeSlowCap {
        fn name(&self) -> &str {
            "io.coop"
        }

        fn execute(
            &self,
            context: &crate::HostcallContext<'_>,
            payload: &[u8],
        ) -> Result<crate::HostcallResponse, crate::HostcallError> {
            if payload == b"fast" {
                return context.respond(b"fast");
            }
            STARTED.fetch_add(1, Ordering::AcqRel);
            {
                let (lock, cv) = &*self.started_notify;
                let mut count = lock.lock().unwrap();
                *count += 1;
                cv.notify_all();
            }
            for _ in 0..160 {
                std::thread::sleep(Duration::from_millis(5));
                if let Err(err) = context.check_control() {
                    if err == crate::HostcallError::Cancelled {
                        CANCELLED_INSIDE.fetch_add(1, Ordering::AcqRel);
                    }
                    return Err(err);
                }
            }
            context.respond(b"slow")
        }
    }

    unsafe extern "C" fn submit_or_cancel(
        state: i64,
        a0: i64,
        a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        // a0 = 0 => submit slow, a0 = 1 => cancel req_id in a1, a0 = 2 => submit fast
        // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
        let Some(heap_call) = (unsafe { (*context).heap_call }) else {
            return STATUS_INVALID_CONTROL;
        };
        // SAFETY: Runtime passes a valid mutable `ScalarContext` for this invocation.
        let Some(effect_call) = (unsafe { (*context).effect_call }) else {
            return STATUS_INVALID_CONTROL;
        };
        if a0 == 1 {
            let cancel_req = wings_abi::EffectRequest {
                operation: wings_abi::EFFECT_CANCEL_REQUEST,
                handler: 0,
                target: a1,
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
            let status = unsafe { effect_call(context, &cancel_req, &mut dummy) };
            if status != STATUS_OK {
                return status;
            }
            // SAFETY: `context` is exclusively owned by this invocation for writing its output.
            unsafe {
                (*context).output = ScalarOutput { state, reply: 0 };
            }
            return STATUS_OK;
        }
        let cap_bytes = b"io.coop";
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
        let body: &[u8] = if a0 == 2 { b"fast" } else { b"slow" };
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
        let all_args = [cap_ref as i64, body_ref as i64];
        let req = wings_abi::EffectRequest {
            operation: wings_abi::EFFECT_ASYNC_HOSTCALL,
            handler: 0,
            target: 0,
            arguments: all_args.as_ptr(),
            count: 2,
            context_count: 0,
            callback: if a0 == 2 { 10 } else { 9 },
            timeout_ms: 5_000,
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
        if a0 == 0 {
            LAST_REQ_IDS.lock().unwrap().push(req_id);
        }
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput { state, reply: 0 };
        }
        STATUS_OK
    }

    unsafe extern "C" fn on_a_done(
        state: i64,
        _a0: i64,
        a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        if a1 != 2 {
            return STATUS_INVALID_CONTROL;
        }
        CALLBACKS.fetch_add(1, Ordering::AcqRel);
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput { state, reply: 0 };
        }
        STATUS_OK
    }

    unsafe extern "C" fn on_b_done(
        state: i64,
        _a0: i64,
        a1: i64,
        _a2: i64,
        _arguments: *const i64,
        context: *mut wings_abi::ScalarContext,
    ) -> u32 {
        if a1 != 0 {
            return STATUS_INVALID_CONTROL;
        }
        B_DONE.fetch_add(1, Ordering::AcqRel);
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput { state, reply: 0 };
        }
        STATUS_OK
    }

    STARTED.store(0, Ordering::Release);
    CANCELLED_INSIDE.store(0, Ordering::Release);
    CALLBACKS.store(0, Ordering::Release);
    B_DONE.store(0, Ordering::Release);
    LAST_REQ_IDS.lock().unwrap().clear();

    let runtime = ResourceAccount::runtime(io_quota());
    let baseline = runtime.used();
    let tenant = runtime.tenant_accounted(io_quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 8,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let started_notify =
        std::sync::Arc::new((std::sync::Mutex::new(0usize), std::sync::Condvar::new()));
    handle.register_async_capability(Arc::new(CooperativeSlowCap {
        started_notify: started_notify.clone(),
    }));
    handle.grant_default_capability("io.coop");

    let mut module = module();
    {
        let data = Arc::get_mut(&mut module.inner).unwrap();
        data.manifest.uses_heap = true;
        data.manifest.capabilities.push(("io.coop".into(), true));
        // module() has 8 handlers (0..=7); append 8=Action, 9=ADone, 10=BDone.
        data.manifest.handlers.push(Handler {
            public: true,
            source_line: None,
            name: "Action".into(),
            kind: wings_abi::HandlerKind::Message,
            parameters: vec![
                ("mode".into(), ValueType::Int),
                ("arg".into(), ValueType::Int),
            ],
            reply: None,
            source_parameters: None,
            context: Vec::new(),
            completion: None,
        });
        for name in ["ADone", "BDone"] {
            data.manifest.handlers.push(Handler {
                public: false,
                source_line: None,
                name: name.into(),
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
        }
        let mut entries = data.entries.to_vec();
        entries.push(submit_or_cancel as ScalarEntry);
        entries.push(on_a_done as ScalarEntry);
        entries.push(on_b_done as ScalarEntry);
        data.entries = entries.into_boxed_slice();
    }

    let actor_a = handle.spawn_with_heap(&module, io_quota(), 64).unwrap();
    let actor_b = handle.spawn_with_heap(&module, io_quota(), 64).unwrap();
    let action = module.handler("Action").unwrap();

    // Submit 6 slow jobs on Actor A (default driver has 2 workers -> 2 running, 4 queued).
    for _ in 0..6 {
        handle.send(actor_a, &action, &[0, 0], 4096).unwrap();
    }
    // Wait until both driver workers are actively executing the first 2 jobs.
    {
        let (lock, cv) = &*started_notify;
        let mut count = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while *count < 2 {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!rem.is_zero(), "timed out waiting for driver workers");
            let (g, _) = cv.wait_timeout(count, rem).unwrap();
            count = g;
        }
    }
    // Wait until all 6 request IDs are recorded, then cancel all 6.
    let req_ids = loop {
        let ids = LAST_REQ_IDS.lock().unwrap().clone();
        if ids.len() == 6 {
            break ids;
        }
        std::thread::sleep(Duration::from_millis(1));
    };
    for id in req_ids {
        handle.send(actor_a, &action, &[1, id], 4096).unwrap();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while CALLBACKS.load(Ordering::Acquire) < 6 && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(CALLBACKS.load(Ordering::Acquire), 6);

    // Actor B submits a fast job; because queued jobs skip execution and running
    // jobs exit cooperatively, Actor B must finish well before the 800ms slow duration.
    let b_start = std::time::Instant::now();
    handle.send(actor_b, &action, &[2, 0], 4096).unwrap();
    while B_DONE.load(Ordering::Acquire) < 1 && b_start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(B_DONE.load(Ordering::Acquire), 1);
    assert!(
        b_start.elapsed() < Duration::from_millis(300),
        "actor B waited too long after cancellation: {:?}",
        b_start.elapsed()
    );

    // Wait briefly for host_io_inflight to hit 0.
    let inflight_deadline = std::time::Instant::now() + Duration::from_secs(1);
    while handle.metrics().host_io_inflight > 0 && std::time::Instant::now() < inflight_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(handle.metrics().host_io_inflight, 0);
    assert_eq!(
        STARTED.load(Ordering::Acquire),
        2,
        "queued cancelled jobs must skip handler.execute"
    );
    assert_eq!(CANCELLED_INSIDE.load(Ordering::Acquire), 2);
    assert_eq!(CALLBACKS.load(Ordering::Acquire), 6);

    // Verify Actor exit also cancels running & queued jobs cooperatively.
    STARTED.store(0, Ordering::Release);
    CANCELLED_INSIDE.store(0, Ordering::Release);
    *started_notify.0.lock().unwrap() = 0;
    for _ in 0..4 {
        handle.send(actor_a, &action, &[0, 0], 4096).unwrap();
    }
    {
        let (lock, cv) = &*started_notify;
        let mut count = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while *count < 2 {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!rem.is_zero());
            let (g, _) = cv.wait_timeout(count, rem).unwrap();
            count = g;
        }
    }
    handle.stop(actor_a).unwrap();
    let exit_deadline = std::time::Instant::now() + Duration::from_millis(400);
    while handle.metrics().host_io_inflight > 0 && std::time::Instant::now() < exit_deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(handle.metrics().host_io_inflight, 0);
    assert_eq!(STARTED.load(Ordering::Acquire), 2);
    assert_eq!(CANCELLED_INSIDE.load(Ordering::Acquire), 2);

    handle.stop(actor_b).unwrap();
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn drain_reports_remaining_host_io_and_completes_once_inflight_exits() {
    struct GatedCap {
        entered: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        release: std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    impl crate::AsyncHostCapability for GatedCap {
        fn name(&self) -> &str {
            "io.gate_drain"
        }

        fn execute(
            &self,
            context: &crate::HostcallContext<'_>,
            _payload: &[u8],
        ) -> Result<crate::HostcallResponse, crate::HostcallError> {
            {
                let (lock, cv) = &*self.entered;
                *lock.lock().unwrap() = true;
                cv.notify_all();
            }
            let (lock, cv) = &*self.release;
            let mut released = lock.lock().unwrap();
            while !*released {
                let (g, _) = cv.wait_timeout(released, Duration::from_millis(2)).unwrap();
                released = g;
                context.check_control()?;
            }
            context.respond(b"done")
        }
    }

    let runtime = ResourceAccount::runtime(io_quota());
    let baseline = runtime.used();
    let tenant = runtime.tenant_accounted(io_quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let entered = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let release = std::sync::Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    handle.register_async_capability(Arc::new(GatedCap {
        entered: entered.clone(),
        release: release.clone(),
    }));
    handle.grant_default_capability("io.gate_drain");

    let mut module = super::async_io::completion_module();
    Arc::get_mut(&mut module.inner)
        .unwrap()
        .manifest
        .capabilities
        .push(("io.gate_drain".into(), true));
    let actor = handle.spawn(&module, io_quota()).unwrap();
    let callback = module.handler("IoDone").unwrap();
    handle
        .submit_async_io(
            actor,
            &callback,
            "io.gate_drain",
            b"x",
            Duration::from_secs(5),
            1024,
        )
        .unwrap();

    {
        let (lock, cv) = &*entered;
        let mut ready = lock.lock().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !*ready {
            let rem = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(!rem.is_zero());
            let (g, _) = cv.wait_timeout(ready, rem).unwrap();
            ready = g;
        }
    }

    let timed_out = handle.drain(Duration::from_millis(20));
    assert!(!timed_out.drained);
    assert_eq!(timed_out.remaining_active, 0);
    assert_eq!(timed_out.remaining_queued, 0);
    assert_eq!(timed_out.remaining_host_io, 1);
    assert_eq!(timed_out.remaining_requests, 1);
    assert_eq!(timed_out.remaining_deferred_replies, 0);

    {
        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let finished = handle.drain(Duration::from_secs(2));
    assert!(finished.drained);
    assert_eq!(finished.remaining_host_io, 0);
    assert_eq!(finished.remaining_requests, 0);
    assert_eq!(finished.remaining_deferred_replies, 0);
    assert_eq!(finished.remaining_active, 0);
    assert_eq!(finished.remaining_queued, 0);

    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), baseline);
}
