use super::*;
use crate::RequestOutcome;
use std::sync::{Arc, Barrier};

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
    std::thread::scope(|scope| {
        for sender in 0..PRODUCERS {
            let mailbox = &mailbox;
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                for sequence in 0..PER_SENDER {
                    let charge = mailbox
                        .inner
                        .account
                        .reserve_envelope_raw(std::mem::size_of::<Envelope>() as u64)
                        .unwrap();
                    let tag = (sequence * PRODUCERS + sender + 1) as u64;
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
        let tag = mailbox.pop().max_steps as usize - 1;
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
            assert!(retained <= 129);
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
            let message =
                envelope_precopied(actor, &handler, &[1], sequence as u64, Reply::NONE).unwrap();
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
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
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
            let message =
                envelope_precopied(actor, &handler, &[1], sequence as u64, Reply::NONE).unwrap();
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
    assert!(actor.mailbox.inner.active.get().is_none());
}

#[test]
fn actor_exec_state_stays_compact() {
    assert!(std::mem::size_of::<ActorExecState>() <= 32);
}
