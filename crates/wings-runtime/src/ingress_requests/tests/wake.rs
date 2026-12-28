use super::*;

#[test]
fn prebound_replies_only_wake_the_current_shard_on_slot_reuse() {
    use std::os::{fd::AsRawFd, unix::net::UnixDatagram};
    let account = ResourceAccount::runtime(Resources {
        bytes: 16384,
        requests: 1,
        ..Resources::default()
    });
    let table = ReplyTable::new(&account, 1).unwrap();
    let mut writes = [0_u64; 2];
    let sockets = [0, 1].map(|shard| {
        let (reader, writer) = UnixDatagram::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        writer.set_nonblocking(true).unwrap();
        table.set_reactor_wake_fd_shard(shard, writer.as_raw_fd());
        (reader, writer)
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    for shard in [1, 0, 1] {
        for outcome in [
            RequestOutcome::Reply(7),
            RequestOutcome::Failed,
            RequestOutcome::Cancelled,
        ] {
            let (mut request, publisher) = table
                .start_on(deadline, &account, ValueType::Int, shard, None, None)
                .unwrap();
            match outcome {
                RequestOutcome::Reply(value) => publisher.complete(value),
                RequestOutcome::Failed => drop(publisher),
                RequestOutcome::Cancelled => {
                    request.cancel().unwrap();
                    drop(publisher);
                }
                _ => unreachable!(),
            }
            writes[usize::from(shard)] += 1;
            assert_eq!(table.wake_writes(), writes[0] + writes[1]);
            for (index, (reader, _)) in sockets.iter().enumerate() {
                let wake = &table.reactor_wakes[index];
                assert_eq!(wake.writes.load(Ordering::Relaxed), writes[index]);
                assert_eq!(wake.writers.load(Ordering::SeqCst), 0);
                if index == usize::from(shard) {
                    assert_eq!(reader.recv(&mut [0]).unwrap(), 1);
                    table.ack_reactor_wake_shard(index);
                    assert!(table.arm_reactor_wait(index));
                }
                assert_eq!(
                    reader.recv(&mut [0]).unwrap_err().kind(),
                    std::io::ErrorKind::WouldBlock
                );
            }
            assert_eq!(request.try_take().unwrap(), Some(outcome));
            assert_eq!(account.used().requests, 0);
        }
    }
    for shard in 0..sockets.len() {
        table.set_reactor_wake_fd_shard(shard, -1);
    }
}

#[test]
fn non_scalar_finish_and_abandon_notify_reactor_wake_fd_immediately() {
    let limits = Resources {
        bytes: 16384,
        processes: 4,
        requests: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let table = ReplyTable::new(&tenant, 2).unwrap();
    let mut fds = [-1; 2];
    // SAFETY: `fds` is a writable 2-element `c_int` array for `pipe(2)`.
    let pipe_rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    assert_eq!(pipe_rc, 0);
    table.set_reactor_wake_fd_shard(0, fds[1]);

    // 1. Slow-path `finish` (e.g. non-scalar string/list/record or Failed) wakes pipe.
    let (mut req1, pub1) = table
        .start(
            Instant::now() + Duration::from_secs(10),
            &account,
            ValueType::ListRef(0),
        )
        .unwrap();
    let list_reply = crate::IntListReply::copy(&account, &[10, 20]).unwrap();
    table.complete(
        pub1.slot,
        pub1.generation,
        RequestOutcome::ReplyList(list_reply),
    );
    drop(pub1);
    let mut byte = 0u8;
    // SAFETY: `fds[0]` is an open pipe read end and `byte` is a valid 1-byte output buffer.
    let nread = unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) };
    assert_eq!(nread, 1);
    table.ack_reactor_wake_shard(0);
    assert!(table.arm_reactor_wait(0));
    assert!(matches!(
        req1.try_take().unwrap(),
        Some(RequestOutcome::ReplyList(_))
    ));

    // 2. Abandon also wakes reactor pipe immediately.
    let (mut req2, pub2) = table
        .start(
            Instant::now() + Duration::from_secs(10),
            &account,
            ValueType::Int,
        )
        .unwrap();
    table.abandon(pub2.slot, pub2.generation);
    drop(pub2);
    // SAFETY: `fds[0]` is an open pipe read end and `byte` is a valid 1-byte output buffer.
    let nread = unsafe { libc::read(fds[0], std::ptr::from_mut(&mut byte).cast(), 1) };
    assert_eq!(nread, 1);
    table.ack_reactor_wake_shard(0);
    assert_eq!(req2.try_take().unwrap(), Some(RequestOutcome::Failed));
    table.notify_reactor_shard(0);
    assert!(!table.arm_reactor_wait(0));
    assert_eq!(table.wake_writes(), 2);
    table.ack_reactor_wake_shard(0);
    assert!(table.arm_reactor_wait(0));

    table.set_reactor_wake_fd_shard(0, -1);
    // SAFETY: Both pipe fds were created by `pipe(2)` above and `fds[1]` has been detached.
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    drop((req1, req2, table, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn reactor_ready_queue_records_slots_and_marks_overflow() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        requests: (REACTOR_READY_QUEUE_CAP + 8) as u64,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let total = REACTOR_READY_QUEUE_CAP + 4;
    let table = ReplyTable::new(&tenant, total).unwrap();
    let mut fds = [-1; 2];
    // SAFETY: `fds` is a writable 2-element `c_int` array for `pipe(2)`.
    let pipe_rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
    assert_eq!(pipe_rc, 0);
    table.set_reactor_wake_fd_shard(0, fds[1]);

    let deadline = Instant::now() + Duration::from_secs(10);
    let (mut req, pub0) = table.start(deadline, &account, ValueType::Int).unwrap();
    let expected_slot = req.slot();
    table.complete(pub0.slot, pub0.generation, RequestOutcome::Reply(42));
    std::mem::forget(pub0);
    let mut ready = [0u16; REACTOR_READY_QUEUE_CAP];
    let (count, overflow) = table.drain_ready_slots(0, &mut ready);
    assert_eq!(count, 1);
    assert!(!overflow);
    assert_eq!(ready[0], expected_slot);
    assert_eq!(req.try_take().unwrap(), Some(RequestOutcome::Reply(42)));

    // Overflow the bounded queue and verify overflow flag triggers scan fallback.
    let mut pending = Vec::with_capacity(total);
    for idx in 0..total {
        let (r, p) = table.start(deadline, &account, ValueType::Int).unwrap();
        table.complete(p.slot, p.generation, RequestOutcome::Reply(idx as i64));
        std::mem::forget(p);
        pending.push(r);
    }
    let (count, overflow) = table.drain_ready_slots(0, &mut ready);
    assert_eq!(count, REACTOR_READY_QUEUE_CAP);
    assert!(overflow);
    for (idx, mut r) in pending.into_iter().enumerate() {
        assert_eq!(
            r.try_take().unwrap(),
            Some(RequestOutcome::Reply(idx as i64))
        );
    }

    table.set_reactor_wake_fd_shard(0, -1);
    // SAFETY: Both pipe fds were created by `pipe(2)` above and `fds[1]` has been detached.
    unsafe {
        libc::close(fds[0]);
        libc::close(fds[1]);
    }
    drop((req, table, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
