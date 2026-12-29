use super::*;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

#[test]
fn local_requests_prefer_the_submitting_worker_but_busy_lookups_allow_balancing() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let config = SchedulerConfig {
        workers: 2,
        capacity: 4,
        requests: 8,
        ..SchedulerConfig::default()
    };
    SchedulerSupervisor::run_local(&tenant, config, 1, |supervisor, primary| {
        let handle = supervisor.handle();
        let module = crate::tests::module();
        let get = module.handler("Get")?;
        let pid = handle.spawn(&module, limits)?;
        let foreign = SchedulerPid {
            scheduler: pid.scheduler ^ 1,
            ..pid
        };
        assert_eq!(LocalWorker::request_origin(foreign, None), None);
        assert_eq!(LocalWorker::request_origin(pid, None), Some(0));
        let timeout = Duration::from_secs(5);
        let (done, finished) = mpsc::channel();
        std::thread::scope(|scope| {
            let peer = primary.spawn_peer(scope, supervisor, 1, move |local| {
                let queues = &handle.shared.run_queues;
                let mailbox = handle
                    .shared
                    .lock()
                    .actor(pid.scheduler, pid)?
                    .mailbox
                    .clone();
                assert_eq!(LocalWorker::request_origin(pid, Some(&mailbox)), Some(1));
                let mut request = handle.request(pid, &get, &[], 64, timeout)?;
                assert_eq!(queues.local_len(1), 1);
                assert_eq!(queues.local_len(0), 0);
                assert_eq!(LocalWorker::request_origin(pid, Some(&mailbox)), None);
                local.poll_io(timeout, |wait| {
                    assert!(wait.is_zero());
                    assert_eq!(queues.changed.parked_mask(), 0);
                });
                local.drive()?;
                assert_eq!(request.try_take()?, Some(RequestOutcome::Reply(0)));
                assert_eq!(handle.snapshot(pid)?.last_worker, Some(1));
                assert_eq!(LocalWorker::request_origin(pid, Some(&mailbox)), Some(1));
                done.send(()).unwrap();
                Ok(())
            })?;
            let completion = finished.recv_timeout(timeout);
            primary.close();
            peer.join().unwrap()?;
            completion.map_err(|error| error.to_string())
        })
    })
    .unwrap();
    drop(tenant);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn local_peer_wakes_its_own_pipe_and_refunds_resources_on_shutdown() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let config = SchedulerConfig {
        workers: 2,
        capacity: 4,
        requests: 8,
        ..SchedulerConfig::default()
    };
    SchedulerSupervisor::run_local(&tenant, config, 1, |supervisor, primary| {
        let handle = supervisor.handle();
        let timeout = Duration::from_secs(2);
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(timeout)).unwrap();
        writer.set_nonblocking(true).unwrap();
        handle.set_reply_wake_fd_shard(1, writer.as_raw_fd());
        let (done, finished) = mpsc::channel();
        let result = std::thread::scope(|scope| {
            let peer = primary.spawn_peer(scope, supervisor, 1, move |worker| {
                let shard = handle.for_reactor_shard(1)?;
                shard.ack_reply_wake_shard(1);
                assert!(shard.arm_reactor_wait());
                worker.poll_io(timeout, |wait| {
                    assert_eq!(wait, timeout);
                    let hub = &shard.shared.run_queues.changed;
                    assert_eq!(hub.parked_mask(), 2);
                    hub.wake_bits(1);
                    assert_eq!(shard.shared.replies.wake_writes(), 0);
                    hub.wake_bits(2);
                    reader.read_exact(&mut [0]).unwrap();
                });
                assert_eq!(shard.shared.run_queues.changed.parked_mask(), 0);
                done.send(()).unwrap();
                Ok(())
            })?;
            let completion = finished.recv_timeout(timeout + timeout);
            primary.close();
            peer.join().unwrap()?;
            completion.map_err(|error| error.to_string())
        });
        supervisor.handle().set_reply_wake_fd_shard(1, -1);
        result
    })
    .unwrap();
    drop(tenant);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn local_worker_rechecks_queues_and_wakes_a_parked_reactor_on_external_ingress() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let config = SchedulerConfig {
        workers: 1,
        capacity: 4,
        requests: 8,
        ..SchedulerConfig::default()
    };
    SchedulerSupervisor::run_local(&tenant, config, 1, |supervisor, worker| {
        let handle = supervisor.handle();
        let module = crate::tests::module();
        let get = module.handler("Get")?;
        let pid = handle.spawn(&module, limits)?;
        let (mut reader, writer) = UnixStream::pair().unwrap();
        let timeout = Duration::from_secs(2);
        reader.set_read_timeout(Some(timeout)).unwrap();
        writer.set_nonblocking(true).unwrap();
        handle.set_reply_wake_fd_shard(0, writer.as_raw_fd());
        handle.ack_reply_wake_shard(0);
        assert!(handle.arm_reactor_wait());
        let mut request = None;
        worker.poll_io(timeout, |wait| {
            assert_eq!(wait, timeout);
            request = Some(std::thread::scope(|scope| {
                scope
                    .spawn(|| handle.request(pid, &get, &[], 64, timeout).unwrap())
                    .join()
                    .unwrap()
            }));
            reader.read_exact(&mut [0]).unwrap();
        });
        handle.ack_reply_wake_shard(0);
        let mut request = request.unwrap();
        assert!(request.try_take()?.is_none());
        worker.poll_io(timeout, |wait| assert!(wait.is_zero()));
        worker.drive()?;
        assert_eq!(request.try_take()?, Some(RequestOutcome::Reply(0)));
        handle.set_reply_wake_fd_shard(0, -1);
        Ok(())
    })
    .unwrap();
    drop(tenant);
    assert_eq!(runtime.used(), Resources::default());
}

unsafe extern "C" fn direct_bump(
    state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    cancellation: *const std::sync::atomic::AtomicU32,
    io: *mut wings_abi::DirectScalarIo,
) -> u32 {
    // SAFETY: the runtime passes a valid cancellation word for this invocation.
    let flags = unsafe { (*cancellation).load(std::sync::atomic::Ordering::SeqCst) };
    if flags & wings_abi::CONTROL_CANCELLED != 0 {
        return wings_abi::STATUS_CANCELLED;
    }
    let next = state + a0;
    // SAFETY: the runtime passes a valid `DirectScalarIo` for this invocation.
    unsafe {
        (*io).output = wings_abi::ScalarOutput {
            state: next,
            reply: next,
        }
    };
    wings_abi::STATUS_OK
}

unsafe extern "C" fn direct_get(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _cancellation: *const std::sync::atomic::AtomicU32,
    io: *mut wings_abi::DirectScalarIo,
) -> u32 {
    // SAFETY: the runtime passes a valid `DirectScalarIo` for this invocation.
    unsafe {
        (*io).output = wings_abi::ScalarOutput {
            state,
            reply: state,
        }
    };
    wings_abi::STATUS_OK
}

unsafe extern "C" fn direct_fail(
    state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _cancellation: *const std::sync::atomic::AtomicU32,
    io: *mut wings_abi::DirectScalarIo,
) -> u32 {
    // SAFETY: the runtime passes a valid `DirectScalarIo` for this invocation.
    unsafe {
        (*io).output = wings_abi::ScalarOutput {
            state: state + 99,
            reply: 99,
        }
    };
    wings_abi::STATUS_DIVISION_BY_ZERO
}

fn direct_scalar_module() -> ScalarModule {
    let mut module = crate::tests::module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    let index = |name: &str| {
        data.manifest
            .handlers
            .iter()
            .position(|handler| handler.name == name)
            .unwrap()
    };
    let mut entries: Vec<Option<wings_abi::DirectScalarEntry>> = vec![None; data.entries.len()];
    entries[index("Bump")] = Some(direct_bump);
    entries[index("Get")] = Some(direct_get);
    entries[index("FailRequest")] = Some(direct_fail);
    data.direct_entries = entries.into_boxed_slice();
    let mut meta = vec![crate::module::DirectHandlerMeta::default(); data.entries.len()];
    for name in ["Bump", "Get", "FailRequest"] {
        meta[index(name)] = crate::module::DirectHandlerMeta {
            base_steps: 8,
            flags: 0,
        };
    }
    data.direct_meta = meta.into_boxed_slice();
    module
}

static DIRECT_BLOCK_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
static DIRECT_BLOCK_ENTERED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static DIRECT_BLOCK_RELEASE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe extern "C" fn direct_blocking_bump(
    state: i64,
    a0: i64,
    _a1: i64,
    _a2: i64,
    _cancellation: *const std::sync::atomic::AtomicU32,
    io: *mut wings_abi::DirectScalarIo,
) -> u32 {
    DIRECT_BLOCK_ENTERED.store(1, std::sync::atomic::Ordering::SeqCst);
    while DIRECT_BLOCK_RELEASE.load(std::sync::atomic::Ordering::SeqCst) == 0 {
        std::thread::yield_now();
    }
    let next = state + a0;
    // SAFETY: the runtime passes a valid `DirectScalarIo` for this invocation.
    unsafe {
        (*io).output = wings_abi::ScalarOutput {
            state: next,
            reply: next,
        }
    };
    wings_abi::STATUS_OK
}

fn blocking_direct_scalar_module() -> ScalarModule {
    let mut module = direct_scalar_module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    let index = data
        .manifest
        .handlers
        .iter()
        .position(|handler| handler.name == "Bump")
        .unwrap();
    data.direct_entries[index] = Some(direct_blocking_bump);
    module
}

#[test]
fn direct_scalar_paths_keep_state_and_drain_counts_exact() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let config = SchedulerConfig {
        workers: 1,
        capacity: 4,
        requests: 8,
        ..SchedulerConfig::default()
    };
    SchedulerSupervisor::run_local(&tenant, config, 1, |supervisor, worker| {
        let handle = supervisor.handle();
        let module = direct_scalar_module();
        handle.register_modules(std::slice::from_ref(&module))?;
        let pid = handle.spawn(&module, limits)?;
        let bump = module.handler("Bump")?;
        let fail = module.handler("FailRequest")?;

        let (ty, value) = worker
            .try_request_direct_scalar(pid, &bump, &[5], 64)
            .expect("direct path should be available")
            .unwrap();
        assert_eq!(ty, wings_abi::ValueType::Int);
        assert_eq!(value, 5);
        assert_eq!(handle.snapshot(pid)?.committed_state, Some(5));
        assert_eq!(handle.shared.active_for_drain(), 0);
        assert_eq!(handle.metrics().active_actors, 0);

        assert!(
            worker
                .try_request_direct_scalar(pid, &fail, &[], 64)
                .is_none()
        );
        assert_eq!(handle.snapshot(pid)?.committed_state, Some(5));
        assert_eq!(handle.shared.active_for_drain(), 0);

        let mailbox = handle
            .shared
            .lock()
            .actor(pid.scheduler, pid)?
            .mailbox
            .clone();
        mailbox.inner.cancel();
        assert!(
            worker
                .try_request_direct_scalar(pid, &bump, &[1], 64)
                .is_none()
        );
        assert_eq!(handle.snapshot(pid)?.committed_state, Some(5));
        mailbox
            .inner
            .cancellation_word()
            .as_atomic()
            .store(0, std::sync::atomic::Ordering::SeqCst);
        let (_, value) = worker
            .try_request_direct_scalar(pid, &bump, &[1], 64)
            .expect("direct path should recover after clearing cancellation")
            .unwrap();
        assert_eq!(value, 6);

        handle.stop(pid)?;
        assert!(
            worker
                .try_request_direct_scalar(pid, &bump, &[1], 64)
                .is_none()
        );
        assert_eq!(handle.shared.active_for_drain(), 0);
        let report = handle.drain(Duration::from_secs(1));
        assert!(report.drained);
        assert_eq!(report.remaining_active, 0);
        Ok(())
    })
    .unwrap();
    drop(tenant);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn direct_scalar_requeues_message_arrived_while_inline_handler_runs() {
    let _serial = DIRECT_BLOCK_TEST_LOCK.lock().unwrap();
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let config = SchedulerConfig {
        workers: 1,
        capacity: 4,
        requests: 8,
        ..SchedulerConfig::default()
    };
    DIRECT_BLOCK_ENTERED.store(0, std::sync::atomic::Ordering::SeqCst);
    DIRECT_BLOCK_RELEASE.store(0, std::sync::atomic::Ordering::SeqCst);
    SchedulerSupervisor::run_local(&tenant, config, 1, |supervisor, worker| {
        let handle = supervisor.handle();
        let module = blocking_direct_scalar_module();
        handle.register_modules(std::slice::from_ref(&module))?;
        let pid = handle.spawn(&module, limits)?;
        let bump = module.handler("Bump")?;
        let add = module.handler("Add")?;
        let sender = handle.clone();
        let sender_add = add.clone();
        let sender = std::thread::spawn(move || {
            while DIRECT_BLOCK_ENTERED.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            sender.send(pid, &sender_add, &[7], 64).unwrap();
            DIRECT_BLOCK_RELEASE.store(1, std::sync::atomic::Ordering::SeqCst);
        });
        let (_, value) = worker
            .try_request_direct_scalar(pid, &bump, &[1], 64)
            .expect("direct path should be available")
            .unwrap();
        assert_eq!(value, 1);
        sender.join().unwrap();
        assert_eq!(handle.snapshot(pid)?.committed_state, Some(1));
        worker.drive()?;
        assert_eq!(handle.snapshot(pid)?.committed_state, Some(8));
        assert_eq!(handle.shared.active_for_drain(), 0);
        Ok(())
    })
    .unwrap();
    drop(tenant);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn direct_scalar_in_flight_only_early_drains_for_a_racing_begin_drain() {
    let _serial = DIRECT_BLOCK_TEST_LOCK.lock().unwrap();
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let config = SchedulerConfig {
        workers: 1,
        capacity: 4,
        requests: 8,
        ..SchedulerConfig::default()
    };
    DIRECT_BLOCK_ENTERED.store(0, std::sync::atomic::Ordering::SeqCst);
    DIRECT_BLOCK_RELEASE.store(0, std::sync::atomic::Ordering::SeqCst);
    SchedulerSupervisor::run_local(&tenant, config, 1, |supervisor, worker| {
        let handle = supervisor.handle();
        let module = blocking_direct_scalar_module();
        handle.register_modules(std::slice::from_ref(&module))?;
        let pid = handle.spawn(&module, limits)?;
        let bump = module.handler("Bump")?;
        let drainer = handle.clone();
        let drainer = std::thread::spawn(move || {
            while DIRECT_BLOCK_ENTERED.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            let report = drainer.drain(Duration::ZERO);
            DIRECT_BLOCK_RELEASE.store(1, std::sync::atomic::Ordering::SeqCst);
            report
        });
        let (_, value) = worker
            .try_request_direct_scalar(pid, &bump, &[1], 64)
            .expect("direct path should be available")
            .unwrap();
        assert_eq!(value, 1);
        let report = drainer.join().unwrap();
        assert!(report.drained);
        assert_eq!(report.remaining_active, 0);
        assert_eq!(handle.shared.active_for_drain(), 0);
        assert!(handle.drain(Duration::ZERO).drained);
        Ok(())
    })
    .unwrap();
    drop(tenant);
    assert_eq!(runtime.used(), Resources::default());
}
