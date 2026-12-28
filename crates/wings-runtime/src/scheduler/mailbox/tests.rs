use super::*;
use crate::RequestOutcome;
use std::sync::{Arc, Barrier};

#[test]
fn batch_publishes_a_prefix_and_rejects_invalid_rows_before_admission() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 128,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            capacity: 4,
            requests: 8,
            ..Default::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let boolean = module.handler("Bool").unwrap();
    assert!(handle.send_batch::<1>(pid, &add, &[], 64).is_err());
    assert!(handle.send_batch(pid, &add, &[[1]; 9], 64).is_err());
    assert!(handle.send_batch(pid, &add, &[[1; 5]], 64).is_err());
    assert!(handle.send_batch(pid, &boolean, &[[1], [2]], 64).is_err());
    let small = handle
        .spawn(
            &module,
            Resources {
                messages: 2,
                ..limits
            },
        )
        .unwrap();
    assert!(handle.send_batch(small, &add, &[[1]; 3], 64).is_err());
    assert_eq!(handle.send_batch(pid, &add, &[[1]; 3], 64).unwrap(), 3);
    assert_eq!(handle.send_batch(pid, &add, &[[2]; 8], 64).unwrap(), 5);
    assert_eq!(handle.send_batch(pid, &add, &[[2]; 3], 64).unwrap(), 3);
    let timeout = Duration::from_secs(5);
    let mut check = handle
        .request(pid, &module.handler("Get").unwrap(), &[], 64, timeout)
        .unwrap();
    assert_eq!(
        check.wait(timeout).unwrap(),
        Some(RequestOutcome::Reply(19))
    );
    drop((check, handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scalar_send_refunds_closed_and_failed_chunk_reservations() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 128,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let add = module.handler("Add").unwrap();
    let process = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid = handle.spawn(&module, process).unwrap();
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        let mailbox = &actor.mailbox;
        let accounts = [actor.account(), &tenant, &runtime];
        let baseline = accounts.map(ResourceAccount::used);
        let closed = AtomicBool::new(true);
        let send = |row: &[i64]| mailbox.try_send_scalar(&closed, &add, row, 64);
        let values = [i64::MIN, 0, 1, i64::MAX, -7];
        for len in 0..=values.len() {
            assert_eq!(send(&values[..len]).unwrap(), None);
            assert_eq!(accounts.map(ResourceAccount::used), baseline);
        }
        closed.store(false, Ordering::Release);
        let rows = (0..=values.len())
            .map(|len| &values[..len])
            .cycle()
            .take(MAILBOX_CHUNK_SIZE);
        for (index, row) in rows.clone().enumerate() {
            assert_eq!(send(row).unwrap(), Some(index != 0));
        }
        let remaining = process.bytes - actor.account().used().bytes;
        let pin = actor
            .account()
            .reserve_bytes(remaining - size_of::<Envelope>() as u64)
            .unwrap();
        let full = accounts.map(ResourceAccount::used);
        assert!(send(&[1]).is_err());
        assert_eq!(mailbox.queued(), MAILBOX_CHUNK_SIZE);
        assert_eq!(accounts.map(ResourceAccount::used), full);
        drop(pin);
        assert_eq!(send(&[1]).unwrap(), Some(true));
        for row in rows {
            assert_eq!(mailbox.pop().arguments(), row);
        }
        assert_eq!(mailbox.pop().arguments(), &[1]);
        assert_eq!(mailbox.queued(), 0);
        assert_eq!(actor.account().used().messages, 0);
    }
    drop((handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn competing_producers_preserve_each_senders_fifo_across_chunks() {
    const PRODUCERS: usize = 8;
    const PER_SENDER: usize = 256;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: (PRODUCERS * PER_SENDER) as u64,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&crate::tests::module(), limits).unwrap();
    let mailbox = {
        let state = handle.shared.lock();
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .clone()
    };
    let barrier = Barrier::new(PRODUCERS);
    let closed = AtomicBool::new(false);
    let add = mailbox.inner.module.handler("Add").unwrap();
    std::thread::scope(|scope| {
        for sender in 0..PRODUCERS {
            let mailbox = &mailbox;
            let barrier = &barrier;
            let closed = &closed;
            let add = &add;
            scope.spawn(move || {
                barrier.wait();
                if sender % 2 == 0 {
                    let mut start = 0;
                    while start < PER_SENDER {
                        let rows: [[i64; 1]; 7] = std::array::from_fn(|offset| {
                            [((start + offset) * PRODUCERS + sender + 1) as i64]
                        });
                        let count = rows.len().min(PER_SENDER - start);
                        start += mailbox.push_batch(add, &rows[..count], 64).unwrap().0;
                    }
                    return;
                }
                for sequence in 0..PER_SENDER {
                    let tag = (sequence * PRODUCERS + sender + 1) as u64;
                    if sender % 4 == 1 {
                        assert!(
                            mailbox
                                .try_send_scalar(closed, add, &[tag as i64], 64)
                                .unwrap()
                                .is_some()
                        );
                        continue;
                    }
                    let charge = mailbox
                        .inner
                        .account
                        .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
                        .unwrap();
                    let message = Envelope::from_parts(
                        0,
                        true,
                        &[],
                        tag,
                        None,
                        Reply::NONE,
                        charge,
                        true,
                        false,
                    )
                    .unwrap();
                    mailbox.push(message).unwrap();
                }
            });
        }
    });
    assert_eq!(mailbox.queued(), PRODUCERS * PER_SENDER);
    let mut next = [0; PRODUCERS];
    for _ in 0..PRODUCERS * PER_SENDER {
        let message = mailbox.pop();
        let tag = message
            .arguments()
            .first()
            .copied()
            .map_or(message.max_steps, |value| value as u64) as usize
            - 1;
        let sender = tag % PRODUCERS;
        assert_eq!(tag / PRODUCERS, next[sender]);
        next[sender] += 1;
    }
    assert_eq!(next, [PER_SENDER; PRODUCERS]);
    assert_eq!(mailbox.queued(), 0);
    assert_eq!(mailbox.inner.account.used().messages, 0);
    drop((mailbox, handle, scheduler, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn segmented_mailbox_allocates_segments_lazily() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 32,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 2,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let bump = module.handler("Bump").unwrap();
    let pid = handle.spawn(&module, limits).unwrap();
    let wait_idle = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while handle.snapshot(pid).unwrap().owner.is_some() {
            assert!(
                Instant::now() < deadline,
                "worker did not release the actor"
            );
            std::thread::yield_now();
        }
    };
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert!(state.capability_grant(pid.slot).is_none());
        assert_eq!(actor.mailbox.allocated_chunks(), 0);
    }
    let mut req = handle
        .request(pid, &bump, &[1], 64, Duration::from_secs(5))
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(1))
    );
    wait_idle();
    assert!(handle.snapshot(pid).unwrap().execution.is_none());
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 0);
    }
    for expected in 2..=9 {
        let mut r = handle
            .request(pid, &bump, &[1], 64, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            r.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(expected))
        );
        if expected == 3 || expected == 8 {
            wait_idle();
            assert!(handle.trim_idle(pid).unwrap());
            assert!(!handle.trim_idle(pid).unwrap());
        }
    }
    // Sweeping past the first chunk allocates the next chunk and retires the
    // first one; once the actor goes idle its cached spare chunk is freed too,
    // keeping steady-state chunk count bounded at 1 instead of growing forever.
    assert!(handle.drain(Duration::from_secs(5)).drained);
    {
        let state = handle.shared.lock();
        let actor = state.actor(handle.shared.identity, pid).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
        assert_eq!(actor.mailbox.inner.growth_charged_bytes(), 0);
    }
    drop((req, handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn cold_mailboxes_release_repeated_activation_storage_and_resume() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 512,
        messages: 256,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 256,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let handler = module.handler("Bump").unwrap();
    let pids: Vec<_> = (0..256)
        .map(|_| handle.spawn(&module, limits).unwrap())
        .collect();
    let timeout = Duration::from_secs(5);
    for round in 1..=3 {
        for &pid in &pids {
            let mut request = handle.request(pid, &handler, &[1], 64, timeout).unwrap();
            assert_eq!(
                request.wait(timeout).unwrap(),
                Some(RequestOutcome::Reply(round))
            );
        }
        if round == 2 {
            let state = handle.shared.lock();
            let retained: usize = pids
                .iter()
                .map(|&pid| {
                    state
                        .actor(handle.shared.identity, pid)
                        .unwrap()
                        .mailbox
                        .allocated_chunks()
                })
                .sum();
            assert!(retained <= crate::scheduler::ready::WARM_MAILBOX_CAPACITY + 1);
        }
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn optional_prefetch_reserves_only_while_active_and_falls_back_at_quota() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let handler = module.handler("Bump").unwrap();
    let process = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid = handle.spawn(&module, process).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        for sequence in 1..=CLAIM_PREFETCH {
            let message = envelope_precopied(
                actor.account(),
                &handler,
                &[1],
                sequence as u64,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        let queued = actor.account().used();
        let pin = actor
            .account()
            .reserve_bytes(process.bytes - queued.bytes)
            .unwrap();
        let claimed = actor.mailbox.pop_for_claim();
        assert_eq!(actor.mailbox.stash_capacity(), 0);
        actor.mailbox.restore(claimed);
        assert_eq!(actor.mailbox.pop().max_steps, 1);
        drop(pin);
        let before = actor.account().used().bytes;
        let claimed = actor.mailbox.pop_for_claim();
        assert_eq!(actor.mailbox.stash_capacity(), CLAIM_PREFETCH);
        assert_eq!(
            actor.account().used().bytes - before,
            (size_of::<Prefetch>() + CLAIM_PREFETCH * size_of::<Envelope>()) as u64
        );
        actor.mailbox.restore(claimed);
        for sequence in 2..=CLAIM_PREFETCH {
            let queued = CLAIM_PREFETCH + 1 - sequence;
            assert!(
                actor
                    .mailbox
                    .try_pop_batch_fast(queued + 1, CLAIM_PREFETCH)
                    .is_none()
            );
            let mut message = actor
                .mailbox
                .try_pop_batch_fast(queued, CLAIM_PREFETCH)
                .unwrap();
            assert_eq!(message.max_steps, sequence as u64);
            message.refund(actor.account());
            assert_eq!(actor.mailbox.queued(), queued - 1);
        }
        assert!(!actor.mailbox.release_active_if_empty_owner(false));
        assert_eq!(actor.account().used(), baseline);
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn idle_boundary_reuses_prepaid_chunk_and_still_trims() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let handler = module.handler("Bump").unwrap();
    let process = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid = handle.spawn(&module, process).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        let pin = actor
            .account()
            .reserve(Resources {
                bytes: process.bytes - baseline.bytes - std::mem::size_of::<Envelope>() as u64,
                ..Resources::default()
            })
            .unwrap();
        for sequence in 1..=3 * MAILBOX_CHUNK_SIZE {
            let message = envelope_precopied(
                actor.account(),
                &handler,
                &[1],
                sequence as u64,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
            assert!(!actor.mailbox.release_active_if_empty_owner(false));
            assert_eq!(actor.mailbox.inner.growth_charged_bytes(), 0);
        }
        drop(pin);
        assert_eq!(actor.account().used(), baseline);
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
    }
    assert!(handle.trim_idle(pid).unwrap());
    assert!(!handle.trim_idle(pid).unwrap());
    drop((handle, scheduler, module, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn fast_slots_pack_four_per_cache_line() {
    assert_eq!(std::mem::size_of::<FastSlot>(), 16);
    let row = [
        FastSlot::default(),
        FastSlot::default(),
        FastSlot::default(),
        FastSlot::default(),
    ];
    let addr0 = std::ptr::from_ref(&row[0]) as usize;
    let addr3 = std::ptr::from_ref(&row[3]) as usize;
    assert_eq!(addr3 - addr0, 48);
}

#[test]
fn fast_slot_epoch_reclamation_synchronizes_readers_and_writers() {
    let slot = Arc::new(FastSlot::default());
    let contention = Arc::new(locks::ContentionCounters::default());
    let barrier = Arc::new(Barrier::new(5));

    let mut handles = Vec::new();
    for _ in 0..4 {
        let slot = Arc::clone(&slot);
        let contention = Arc::clone(&contention);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            for iter in 1..=1000u32 {
                // `with_mailbox` must be safe under concurrent generation
                // churn and `clear` without ever writing to `FastSlot`.
                let _ = slot.with_mailbox(iter, Some(&contention), |mb| mb.queued());
            }
        }));
    }
    let writer_slot = Arc::clone(&slot);
    let writer_contention = Arc::clone(&contention);
    let writer_barrier = Arc::clone(&barrier);
    handles.push(std::thread::spawn(move || {
        writer_barrier.wait();
        for iter in 1..=400u32 {
            writer_slot.generation.store(iter, Ordering::Release);
            writer_slot.clear(Some(&writer_contention));
        }
    }));

    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(slot.generation.load(Ordering::Acquire), 0);
}

#[test]
fn cold_mailbox_does_not_activate_on_inspection() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 32,
        requests: 16,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(&tenant, SchedulerConfig::default()).unwrap();
    let handle = scheduler.handle();
    let pid = handle.spawn(&crate::tests::module(), limits).unwrap();
    assert_eq!(handle.snapshot(pid).unwrap().queued, 0);
    let state = handle.shared.lock();
    let actor = state.actor(handle.shared.identity, pid).unwrap();
    assert!(actor.mailbox.inner.active_queue().is_none());
}

#[test]
fn actor_exec_state_stays_compact() {
    assert!(std::mem::size_of::<ActorExecState>() <= 24);
}

#[test]
fn active_mailbox_separates_producer_and_consumer_cache_lines() {
    let boxed = crate::heap::try_box(super::ActiveMailbox::default()).unwrap();
    let base = std::ptr::from_ref(&*boxed) as usize;
    let align = std::mem::align_of::<super::ActiveMailbox>();
    assert_eq!(base % align, 0);
    let tail_line = (std::ptr::from_ref(&boxed.tail) as usize) / align;
    let chunk_line = (std::ptr::from_ref(&boxed.tail_chunk) as usize) / align;
    let first_line = (std::ptr::from_ref(&boxed.first_chunk) as usize) / align;
    let head_line = (std::ptr::from_ref(&boxed.head) as usize) / align;
    let stash_line = (std::ptr::from_ref(&boxed.stash) as usize) / align;
    assert_eq!(tail_line, chunk_line);
    assert_ne!(tail_line, first_line);
    assert_eq!(first_line, head_line);
    assert_eq!(first_line, stash_line);
}
