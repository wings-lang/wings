use super::*;
use std::sync::mpsc;

struct SlowReverseCapability {
    delay: Duration,
}

impl AsyncHostCapability for SlowReverseCapability {
    fn name(&self) -> &str {
        "io.reverse"
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        std::thread::sleep(self.delay);
        context.check_control()?;
        let mut out = payload.to_vec();
        out.reverse();
        context.respond_owned(out)
    }
}

struct PanicCapability;

impl AsyncHostCapability for PanicCapability {
    fn name(&self) -> &str {
        "io.panic"
    }

    fn execute(
        &self,
        _context: &HostcallContext<'_>,
        _payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        panic!("injected async capability panic");
    }
}

fn submit_for_test(
    driver: &AsyncDriver,
    account: &ResourceAccount,
    capability: &str,
    tx: &mpsc::Sender<(u64, u32, Vec<u8>)>,
) -> u64 {
    let grant = CapabilityGrant::new(["io.reverse", "io.panic"]);
    let cancel = CancellationToken::default();
    driver
        .submit(
            AsyncJobRequest {
                grant: &grant,
                account,
                cancellation: &cancel,
                timeout: Duration::from_secs(2),
                capability,
                payload: b"abc",
            },
            Box::new({
                let tx = tx.clone();
                move |id, status, response| {
                    let body = response.map(|r| r.as_slice().to_vec()).unwrap_or_default();
                    let _ = tx.send((id, status, body));
                }
            }),
        )
        .unwrap()
}

#[test]
fn async_driver_recovers_from_spawn_failure_and_capability_panic() {
    let limits = Resources {
        bytes: 2 << 20,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let process = tenant.process_accounted(limits).unwrap();
    let baseline = runtime.used();
    let driver = AsyncDriver::new(AsyncDriverConfig {
        workers: 1,
        max_inflight: 4,
        ..AsyncDriverConfig::default()
    });
    driver.register(Arc::new(SlowReverseCapability {
        delay: Duration::ZERO,
    }));
    driver.register(Arc::new(PanicCapability));
    driver.inner.fail_spawns.store(1, Ordering::Release);

    let (tx, rx) = mpsc::channel();
    let spawn_failed = submit_for_test(&driver, &process, "io.reverse", &tx);
    let (id, status, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(id, spawn_failed);
    assert_eq!(status, wings_abi::STATUS_HOSTCALL_REJECTED);
    assert!(body.is_empty());
    assert_eq!(driver.inflight(), 0, "failed spawn must refund inflight");

    let panicked = submit_for_test(&driver, &process, "io.panic", &tx);
    let (id, status, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(id, panicked);
    assert_eq!(status, wings_abi::STATUS_HOSTCALL_REJECTED);
    assert!(body.is_empty());
    let deadline = Instant::now() + Duration::from_secs(2);
    while driver.inflight() != 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(driver.inflight(), 0, "panic must refund inflight");

    let completed = submit_for_test(&driver, &process, "io.reverse", &tx);
    let (id, status, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(id, completed);
    assert_eq!(status, wings_abi::STATUS_OK);
    assert_eq!(body, b"cba");

    driver.shutdown();
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn async_driver_shutdown_completes_queued_jobs_as_cancelled() {
    let limits = Resources {
        bytes: 2 << 20,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let process = tenant.process_accounted(limits).unwrap();
    let baseline = runtime.used();
    let driver = AsyncDriver::new(AsyncDriverConfig {
        workers: 1,
        max_inflight: 4,
        ..AsyncDriverConfig::default()
    });
    driver.register(Arc::new(SlowReverseCapability {
        delay: Duration::from_millis(100),
    }));

    let (tx, rx) = mpsc::channel();
    let running = submit_for_test(&driver, &process, "io.reverse", &tx);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !driver
        .inner
        .local_lane
        .queue
        .lock()
        .unwrap()
        .jobs
        .is_empty()
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(1));
    }
    let queued = submit_for_test(&driver, &process, "io.reverse", &tx);
    driver.shutdown();

    let mut results: Vec<_> = rx.try_iter().collect();
    results.sort_by_key(|(id, _, _)| *id);
    assert_eq!(results.len(), 2, "every accepted job must complete once");
    assert_eq!(results[0].0, running);
    assert_eq!(results[0].1, wings_abi::STATUS_OK);
    assert_eq!(results[1].0, queued);
    assert_eq!(results[1].1, wings_abi::STATUS_CANCELLED);
    assert!(results[1].2.is_empty());
    assert_eq!(driver.inflight(), 0);
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn async_driver_executes_off_worker_and_refunds_account_on_completion() {
    let limits = Resources {
        bytes: 2 << 20,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let process = tenant.process_accounted(limits).unwrap();
    let baseline = runtime.used();

    let driver = AsyncDriver::new(AsyncDriverConfig {
        workers: 1,
        max_inflight: 4,
        ..AsyncDriverConfig::default()
    });
    driver.register(Arc::new(SlowReverseCapability {
        delay: Duration::from_millis(15),
    }));

    let grant = CapabilityGrant::new(["io.reverse"]);
    let cancel = CancellationToken::default();
    let (tx, rx) = mpsc::channel();
    let caller_thread = std::thread::current().id();
    let req_id = driver
        .submit(
            AsyncJobRequest {
                grant: &grant,
                account: &process,
                cancellation: &cancel,
                timeout: Duration::from_secs(2),
                capability: "io.reverse",
                payload: b"wings-io",
            },
            Box::new(move |id, status, resp| {
                let worker_thread = std::thread::current().id();
                let body = resp.map(|r| r.as_slice().to_vec()).unwrap_or_default();
                let _ = tx.send((id, status, body, worker_thread));
            }),
        )
        .unwrap();
    let (done_id, status, body, worker_thread) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(done_id, req_id);
    assert_eq!(status, wings_abi::STATUS_OK);
    assert_eq!(body, b"oi-sgniw");
    assert_ne!(worker_thread, caller_thread);
    assert!(
        driver.inner.port_lane.threads.lock().unwrap().is_empty(),
        "unused port lane must spawn zero worker threads"
    );

    driver.shutdown();
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn async_driver_enforces_capability_grant_and_cancellation() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let process = tenant.process_accounted(limits).unwrap();
    let baseline = runtime.used();

    let driver = AsyncDriver::new(AsyncDriverConfig::default());
    driver.register(Arc::new(SlowReverseCapability {
        delay: Duration::ZERO,
    }));

    let empty_grant = CapabilityGrant::default();
    let cancel = CancellationToken::default();
    let err = driver
        .submit(
            AsyncJobRequest {
                grant: &empty_grant,
                account: &process,
                cancellation: &cancel,
                timeout: Duration::from_secs(1),
                capability: "io.reverse",
                payload: b"x",
            },
            Box::new(|_, _, _| {}),
        )
        .unwrap_err();
    assert!(matches!(err, HostcallError::Unauthorized(_)));

    cancel.cancel();
    let grant = CapabilityGrant::new(["io.reverse"]);
    let err = driver
        .submit(
            AsyncJobRequest {
                grant: &grant,
                account: &process,
                cancellation: &cancel,
                timeout: Duration::from_secs(1),
                capability: "io.reverse",
                payload: b"x",
            },
            Box::new(|_, _, _| {}),
        )
        .unwrap_err();
    assert_eq!(err, HostcallError::Cancelled);

    driver.shutdown();
    assert_eq!(runtime.used(), baseline);
}

#[test]
fn slow_ports_are_isolated_from_store_and_log_workers() {
    let _reaper_guard = crate::host::port::PORT_REAPER_TEST_LOCK.read().unwrap();
    let limits = Resources {
        bytes: 32 << 20,
        processes: 8,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let process = tenant.process_accounted(limits).unwrap();
    let baseline = runtime.used();

    let dir = std::env::temp_dir().join(format!("wings-port-isolation-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(crate::StoreCapability::open(&dir).unwrap());
    let script = dir.join("slow_port.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 0.35\nprintf '\\0\\0\\0\\2ok'\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let driver = AsyncDriver::configured(
        AsyncDriverConfig {
            workers: 2,
            io_workers: 1,
            max_inflight: 64,
            inbound_max_sockets: 16,
        },
        None,
        None,
    );
    driver.register(store);
    driver.register(Arc::new(crate::LogCapability));
    let spec = format!("port.slow={}", script.display());
    let port_cfg = crate::host::port::PortConfig::new(&spec, None).unwrap();
    driver.register_port(port_cfg).unwrap();

    let mut grant1 =
        CapabilityGrant::new(["port.slow", crate::STORE_CAPABILITY, crate::LOG_CAPABILITY]);
    assert!(driver.bind("port.slow", &mut grant1, None).unwrap());
    let mut grant2 =
        CapabilityGrant::new(["port.slow", crate::STORE_CAPABILITY, crate::LOG_CAPABILITY]);
    assert!(driver.bind("port.slow", &mut grant2, None).unwrap());

    // Saturate every worker in the port lane with 200ms subprocess calls.
    let cancel = CancellationToken::default();
    let (ptx, prx) = mpsc::channel();
    for g in [&grant1, &grant2] {
        let tx = ptx.clone();
        driver
            .submit(
                AsyncJobRequest {
                    grant: g,
                    account: &process,
                    cancellation: &cancel,
                    timeout: Duration::from_secs(5),
                    capability: "port.slow",
                    payload: b"go",
                },
                Box::new(move |id, status, _| {
                    let _ = tx.send((id, status));
                }),
            )
            .unwrap();
    }
    std::thread::sleep(Duration::from_millis(25));

    // Local `io.store` and `log.json` requests with a 150ms timeout (strictly
    // below the 350ms slow-port sleep) must complete promptly with zero timeouts
    // while both slow ports occupy the port lane.
    for _ in 0..4 {
        let (tx, rx) = mpsc::channel();
        let t0 = Instant::now();
        driver
            .submit(
                AsyncJobRequest {
                    grant: &grant1,
                    account: &process,
                    cancellation: &cancel,
                    timeout: Duration::from_millis(150),
                    capability: crate::STORE_CAPABILITY,
                    payload: br#"{"key":1}"#,
                },
                Box::new(move |_, status, _| {
                    let _ = tx.send((status, t0.elapsed()));
                }),
            )
            .unwrap();
        let (status, lat) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            status,
            wings_abi::STATUS_OK,
            "io.store timed out under slow port load"
        );
        assert!(
            lat < Duration::from_millis(150),
            "io.store queued too long: {lat:?}"
        );

        let (tx, rx) = mpsc::channel();
        let t0 = Instant::now();
        driver
            .submit(
                AsyncJobRequest {
                    grant: &grant1,
                    account: &process,
                    cancellation: &cancel,
                    timeout: Duration::from_millis(150),
                    capability: crate::LOG_CAPABILITY,
                    payload: br#"{"ok":true}"#,
                },
                Box::new(move |_, status, _| {
                    let _ = tx.send((status, t0.elapsed()));
                }),
            )
            .unwrap();
        let (status, lat) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            status,
            wings_abi::STATUS_OK,
            "log.json timed out under slow port load"
        );
        assert!(
            lat < Duration::from_millis(150),
            "log.json queued too long: {lat:?}"
        );
    }

    for _ in 0..2 {
        let (_, status) = prx.recv_timeout(Duration::from_secs(6)).unwrap();
        assert_eq!(status, wings_abi::STATUS_OK);
    }
    driver.shutdown();
    drop((grant1, grant2, driver));
    let _ = std::fs::remove_dir_all(&dir);
    let deadline = Instant::now() + Duration::from_secs(2);
    while runtime.used() != baseline && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(runtime.used(), baseline);
}
