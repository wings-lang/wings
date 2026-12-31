use super::*;

#[test]
fn ready_publication_after_an_empty_claim_prevents_parking_without_removing_retry_backoff() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 2,
        messages: 4,
        requests: 2,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 2,
            requests: 2,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pid = handle.spawn(&module, limits).unwrap();
    let handler = module.handler("Drop").unwrap();
    let mut state = handle.shared.lock();
    let original_queues =
        std::mem::replace(&mut state.run_queues, ready::RunQueues::new(2).unwrap());
    assert!(state.pop_ready(0).is_none());
    assert!(state.should_park(0, false, false));
    let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
    let message = envelope(
        actor,
        &handler,
        &[],
        32,
        ListPayload::default(),
        BytePayload::default(),
        Reply::NONE,
    )
    .unwrap();
    actor.mailbox.push(message).unwrap();
    state.enqueue(pid);
    assert!(!state.should_park(0, false, false));
    assert!(state.should_park(1, false, false));
    assert!(state.should_park(0, false, true));
    assert!(!state.should_park(0, true, true));
    assert!(!state.should_park(1, true, false));
    assert_eq!(state.pop_ready(0), Some(pid.slot as usize));
    assert!(state.pop_ready(0).is_none());
    assert!(state.should_park(0, false, false));
    state.run_queues = original_queues;
    state.enqueue(pid);
    drop(state);
    drop((scheduler, handle, handler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn large_mailboxes_preserve_fifo_wraparound_and_reserved_starting_position() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 4,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    for capacity in [100, 256] {
        // The message quota is the mailbox bound: it admits exactly `capacity`
        // outstanding envelopes.
        let pid = handle
            .spawn(
                &module,
                Resources {
                    messages: capacity as u64,
                    ..limits
                },
            )
            .unwrap();
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        for sequence in 1..=capacity {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence as u64,
                ListPayload::default(),
                BytePayload::default(),
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        let first = actor.mailbox.pop_for_claim();
        // A claimed message keeps its quota charge until its handler finishes,
        // so the process still counts as full while it is in flight.
        let baseline_full = actor.account().used();
        assert!(
            envelope(
                actor,
                &handler,
                &[],
                1000,
                ListPayload::default(),
                BytePayload::default(),
                Reply::NONE
            )
            .is_err()
        );
        assert_eq!(actor.account().used(), baseline_full);
        actor.mailbox.restore(first);
        for sequence in 1..=capacity / 2 {
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
        }
        let extra = envelope(
            actor,
            &handler,
            &[],
            999,
            ListPayload::default(),
            BytePayload::default(),
            Reply::NONE,
        )
        .unwrap();
        actor.mailbox.push(extra).unwrap();
        // Popping half the messages refunded half the quota; the refill below
        // uses all of it, so one more envelope is refused.
        for sequence in capacity + 1..capacity + capacity / 2 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence as u64,
                ListPayload::default(),
                BytePayload::default(),
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        assert!(
            envelope(
                actor,
                &handler,
                &[],
                capacity as u64 + capacity as u64 / 2,
                ListPayload::default(),
                BytePayload::default(),
                Reply::NONE
            )
            .is_err()
        );
        for sequence in capacity / 2 + 1..=capacity {
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
        }
        assert_eq!(actor.mailbox.pop().max_steps, 999);
        for sequence in capacity + 1..capacity + capacity / 2 {
            assert_eq!(actor.mailbox.pop().max_steps, sequence as u64);
        }
        assert_eq!(actor.mailbox.queued(), 0);
        assert!(actor.mailbox.stash_capacity() > 0);
        assert!(!actor.mailbox.release_active_if_empty_owner(false));
        assert_eq!(actor.mailbox.stash_capacity(), 0);
        let mut expected = baseline;
        expected.bytes += actor.mailbox.inner.growth_charged_bytes();
        assert_eq!(actor.account().used(), expected);
        drop(state);
        handle.stop(pid).unwrap();
    }
    drop((scheduler, handle, module, handler, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn ready_queues_preserve_fifo_uniqueness_removal_and_generation_reuse() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 16,
        requests: 4,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 6,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pids: Vec<_> = (0..6)
        .map(|_| handle.spawn(&module, limits).unwrap())
        .collect();
    let mut state = handle.shared.lock();
    let original_queues =
        std::mem::replace(&mut state.run_queues, ready::RunQueues::new(2).unwrap());
    for pid in &pids {
        let message = envelope(
            state.actor(handle.shared.identity, *pid).unwrap(),
            &module.handler("Drop").unwrap(),
            &[],
            32,
            ListPayload::default(),
            BytePayload::default(),
            Reply::NONE,
        )
        .unwrap();
        state
            .actor_mut(handle.shared.identity, *pid)
            .unwrap()
            .mailbox
            .push(message)
            .unwrap();
        state.enqueue(*pid);
        state.enqueue(*pid);
    }
    state.remove_ready(2);
    assert_eq!(state.pop_ready(0), Some(0));
    assert_eq!(state.pop_ready(0), Some(4));
    assert_eq!(state.pop_ready(0), None);
    state.remove_ready(5);
    state.remove_ready(1);
    assert_eq!(state.pop_ready(1), Some(3));
    assert_eq!(state.pop_ready(1), None);
    state.enqueue(pids[2]);
    state.enqueue(pids[4]);
    let retired = state.retire(handle.shared.identity, pids[2]).unwrap();
    assert_eq!(state.pop_ready(0), Some(4));
    assert_eq!(state.pop_ready(0), None);
    assert_eq!(state.reserve_slot().unwrap(), 2);
    let replacement = state.pid(handle.shared.identity, 2);
    assert_ne!(replacement, pids[2]);
    retired.mailbox.exec_lock().set_retired(false);
    retired
        .mailbox
        .inner
        .stopping
        .store(false, std::sync::atomic::Ordering::Release);
    retired
        .mailbox
        .inner
        .retired
        .store(false, std::sync::atomic::Ordering::Release);
    state.slots[2].actor = Some(retired.into_actor());
    state.slots[2].creating = false;
    state.enqueue(pids[2]);
    assert_eq!(state.pop_ready(0), None);
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(0), Some(2));
    assert_eq!(state.pop_ready(0), None);
    {
        let actor = state
            .actor_mut(handle.shared.identity, replacement)
            .unwrap();
        actor.mailbox.exec_lock().set_owner(Some(0));
    }
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(0), None);
    {
        let actor = state
            .actor_mut(handle.shared.identity, replacement)
            .unwrap();
        let mut exec = actor.mailbox.exec_lock();
        exec.set_owner(None);
        exec.set_last_worker(Some(0));
    }
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(0), Some(2));
    // Sticky affinity keeps the actor on worker 0 until worker 0 builds queued
    // backlog, at which point wakeups spill to an idle peer.
    state.run_queues.set_active(0, 1);
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(0), Some(2));
    for pid in [pids[0], pids[4]] {
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        actor.mailbox.exec_lock().set_last_worker(Some(0));
        state.enqueue(pid);
    }
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(1), Some(2));
    assert_eq!((state.pop_ready(0), state.pop_ready(0)), (Some(0), Some(4)));
    state.run_queues.set_active(0, 0);
    {
        let actor = state
            .actor_mut(handle.shared.identity, replacement)
            .unwrap();
        actor.mailbox.mark_stopping();
    }
    state.enqueue(replacement);
    assert_eq!(state.pop_ready(1), None);
    state.run_queues = original_queues;
    drop(state);
    drop((scheduler, handle, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn cold_stack_process_denial_preserves_fifo_until_quota_is_released() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 16,
        requests: 4,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 2,
            requests: 4,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    // Two queued messages fill the process message quota.
    let blocked = handle
        .spawn(
            &module,
            Resources {
                bytes: 8 << 20,
                messages: 2,
                ..limits
            },
        )
        .unwrap();
    let healthy = handle.spawn(&module, limits).unwrap();
    let account = handle
        .shared
        .lock()
        .actor(handle.shared.identity, blocked)
        .unwrap()
        .account()
        .clone();
    let guard = account
        .reserve(Resources {
            bytes: account.limit().bytes
                - account.used().bytes
                - (2 * std::mem::size_of::<Envelope>()) as u64
                - INVOCATION_BYTES,
            ..Resources::default()
        })
        .unwrap();
    let bump = module.handler("Bump").unwrap();
    let mut first = handle
        .request(blocked, &bump, &[7], 32, Duration::from_secs(5))
        .unwrap();
    let mut second = handle
        .request(blocked, &bump, &[9], 32, Duration::from_secs(5))
        .unwrap();
    for expected in 1..=4 {
        let mut request = handle
            .request(healthy, &bump, &[1], 32, Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            request.wait(Duration::from_secs(5)).unwrap(),
            Some(RequestOutcome::Reply(expected))
        );
        let snapshot = handle.snapshot(blocked).unwrap();
        assert_eq!(snapshot.committed_state, Some(0));
        assert_eq!(snapshot.resources.messages, 2);
        assert_eq!(first.try_take().unwrap(), None);
        assert_eq!(second.try_take().unwrap(), None);
        // A claimed message keeps its quota charge until it finishes, so the
        // quota stays full however far the blocked actor has progressed.
        assert!(
            handle
                .request(blocked, &bump, &[1], 32, Duration::from_secs(5))
                .err()
                .unwrap()
                .is_resource_exhausted_at(ResourceLevel::Process)
        );
    }
    drop(guard);
    assert_eq!(
        first.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(7))
    );
    assert_eq!(
        second.wait(Duration::from_secs(5)).unwrap(),
        Some(RequestOutcome::Reply(16))
    );
    assert_eq!(handle.snapshot(blocked).unwrap().committed_state, Some(16));
    drop((first, second, account, handle, scheduler, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn work_stealing_claims_congested_peer_without_stealing_uncontested_single_actor() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 8,
        requests: 2,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 4,
            requests: 1,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let pid0 = handle.spawn(&module, limits).unwrap();
    let pid1 = handle.spawn(&module, limits).unwrap();
    let pid2 = handle.spawn(&module, limits).unwrap();
    let mut state = handle.shared.lock();
    for pid in [pid0, pid1, pid2] {
        let message = envelope(
            state.actor(handle.shared.identity, pid).unwrap(),
            &module.handler("Drop").unwrap(),
            &[],
            32,
            ListPayload::default(),
            BytePayload::default(),
            Reply::NONE,
        )
        .unwrap();
        state
            .actor_mut(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .push(message)
            .unwrap();
    }
    let mb0 = (*state.actor(handle.shared.identity, pid0).unwrap().mailbox).clone();
    let mb2 = (*state.actor(handle.shared.identity, pid2).unwrap().mailbox).clone();
    let queues = ready::RunQueues::new(2).unwrap();

    // Enqueue one actor on worker 0 while worker 0 is idle (active == 0):
    // worker 1 must not steal an uncontested single ready actor.
    assert!(mb0.mark_enqueued_if_nonempty());
    mb0.exec_lock().set_queued(true);
    queues.push_deferred(0, mb0.clone());
    assert!(!queues.has_stealable(1));
    assert!(queues.claim_or_steal(1).is_none());

    // Once a second actor is queued on worker 0 (len > 1), worker 1 steals
    // the oldest waiting actor (pid0) and records its migration.
    assert!(mb2.mark_enqueued_if_nonempty());
    mb2.exec_lock().set_queued(true);
    queues.push_deferred(0, mb2.clone());
    assert!(queues.has_stealable(1));
    {
        let stolen = queues
            .claim_or_steal(1)
            .expect("worker 1 should steal from congested worker 0");
        assert_eq!(stolen.mailbox.inner.pid(), pid0);
        let mut exec = stolen.mailbox.exec_lock();
        assert_eq!(exec.owner(), Some(1));
        assert_eq!(exec.last_worker(), Some(1));
        exec.set_owner(None);
        exec.put_claimed_image(stolen.image);
        stolen.mailbox.set_active_or_queued(false);
    }
    queues.dec_active(1);

    queues.set_active(0, 1);
    assert!(!queues.has_stealable(1));
    let mb1 = (*state.actor(handle.shared.identity, pid1).unwrap().mailbox).clone();
    assert!(mb1.mark_enqueued_if_nonempty());
    mb1.exec_lock().set_queued(true);
    queues.push_request_and_wake(0, mb1);
    assert!(queues.has_stealable(1));
    {
        let stolen = queues
            .claim_or_steal(1)
            .expect("worker 1 should steal urgent actor while worker 0 is active");
        assert_eq!(stolen.mailbox.inner.pid(), pid1);
        let mut exec = stolen.mailbox.exec_lock();
        exec.set_owner(None);
        exec.put_claimed_image(stolen.image);
        stolen.mailbox.set_active_or_queued(false);
    }
    queues.dec_active(1);
    assert!(!queues.has_stealable(1));
    assert_eq!(queues.pop_ready_slot(0), Some(pid2.slot as usize));
    queues.set_active(0, 0);
    drop(queues);
    drop(state);
    drop((mb0, mb2, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn request_and_lifo_slots_share_a_bound_on_fifo_starvation() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 8,
        messages: 64,
        requests: 8,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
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
    let module = crate::tests::module();
    let pids: Vec<_> = (0..5)
        .map(|_| handle.spawn(&module, limits).unwrap())
        .collect();
    let mailboxes: Vec<_> = {
        let state = handle.shared.lock();
        pids.iter()
            .map(|&pid| (*state.actor(handle.shared.identity, pid).unwrap().mailbox).clone())
            .collect()
    };
    let queues = ready::RunQueues::new(1).unwrap();

    queues.push_deferred(0, mailboxes[0].clone());
    queues.enqueue_request_pushed(mailboxes[1].clone(), None);
    assert_eq!(queues.pop_ready_slot(0), Some(pids[1].slot as usize));
    queues.enqueue_lifo_pushed(0, mailboxes[2].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[2].slot as usize));
    queues.enqueue_lifo_pushed(0, mailboxes[3].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[3].slot as usize));
    queues.enqueue_request_pushed(mailboxes[4].clone(), None);
    assert_eq!(queues.pop_ready_slot(0), Some(pids[0].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), Some(pids[4].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), None);

    // Pushing two LIFO items back-to-back demotes the first to FIFO instead of losing it.
    queues.enqueue_lifo_pushed(0, mailboxes[1].clone());
    queues.enqueue_lifo_pushed(0, mailboxes[2].clone());
    assert_eq!(queues.pop_ready_slot(0), Some(pids[2].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), Some(pids[1].slot as usize));
    assert_eq!(queues.pop_ready_slot(0), None);

    queues.push_deferred(0, mailboxes[0].clone());
    queues.enqueue_lifo_pushed(0, mailboxes[1].clone());
    queues.enqueue_request_pushed(mailboxes[2].clone(), None);
    queues.enqueue_request_pushed(mailboxes[3].clone(), None);
    for index in [2, 1, 0, 3] {
        assert_eq!(queues.pop_ready_slot(0), Some(pids[index].slot as usize));
    }
    assert_eq!(queues.pop_ready_slot(0), None);

    drop((queues, mailboxes, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}
