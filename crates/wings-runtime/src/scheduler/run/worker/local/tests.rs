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
