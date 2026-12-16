use super::*;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;

#[test]
fn local_worker_rechecks_queues_and_wakes_a_parked_reactor_on_external_ingress() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let vm = ResourceAccount::vm(limits);
    let tenant = vm.tenant_accounted(limits).unwrap();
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
    assert_eq!(vm.used(), Resources::default());
}
