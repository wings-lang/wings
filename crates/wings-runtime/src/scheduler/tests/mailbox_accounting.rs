use super::*;

#[test]
fn elastic_mailbox_stash_allocates_lazily_and_reclaims_on_idle() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 8,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = crate::tests::module();
    let pid = handle.spawn(&module, limits).unwrap();
    let mailbox = handle
        .shared
        .lock()
        .actor(handle.shared.identity, pid)
        .unwrap()
        .mailbox
        .clone();
    // Freshly spawned actor allocates 0 bytes of stash heap backing.
    assert_eq!(mailbox.stash_capacity(), 0);

    let add = module.handler("Add").unwrap();
    let bump = module.handler("Bump").unwrap();
    for _ in 0..16 {
        handle.send(pid, &add, &[1], 1_000).unwrap();
    }
    let mut req = handle
        .request(pid, &bump, &[0], 1_000, Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        req.wait(Duration::from_secs(2)).unwrap(),
        Some(RequestOutcome::Reply(16))
    );
    // Drain the scheduler so all workers are idle before inspecting stash capacity.
    assert!(handle.drain(Duration::from_secs(2)).drained);
    let _exec = mailbox.exec_lock();
    assert_eq!(mailbox.stash_capacity(), 0);
    drop(_exec);
    drop((req, mailbox, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn chunked_mailbox_reclaims_burst_chunks_during_drain_and_recovers_from_chunk_quota_denial() {
    // Burst size: large enough to span many chunks.
    const MAX_MAILBOX: usize = 256;
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 512,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let drop_handler = module.handler("Drop").unwrap();

    // 1. Burst to full MAX_MAILBOX, then drain chunk by chunk and verify
    //    chunks are freed and refunded as they are consumed (not held until exit).
    let pid = handle.spawn(&module, limits).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let baseline = actor.account().used();
        assert_eq!(actor.mailbox.allocated_chunks(), 0);

        for seq in 0..MAX_MAILBOX {
            let msg = envelope(
                actor,
                &drop_handler,
                &[],
                seq as u64,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(msg).unwrap();
        }
        let peak_chunks = actor.mailbox.allocated_chunks();
        let peak_growth = actor.mailbox.inner.growth_charged_bytes();
        assert_eq!(peak_chunks, MAX_MAILBOX / mailbox::MAILBOX_CHUNK_SIZE);
        assert!(peak_growth > 0);

        // Drain half the burst: consumed chunks beyond the single spare cache
        // must already be freed and refunded while the mailbox is still non-empty.
        for seq in 0..MAX_MAILBOX / 2 {
            assert_eq!(actor.mailbox.pop().max_steps, seq as u64);
        }
        assert!(actor.mailbox.allocated_chunks() < peak_chunks);
        assert!(actor.mailbox.inner.growth_charged_bytes() < peak_growth);

        // Drain the rest and simulate idle ownership release: spare chunk is
        // freed, leaving only the active chunk (0 growth bytes charged).
        for seq in MAX_MAILBOX / 2..MAX_MAILBOX {
            assert_eq!(actor.mailbox.pop().max_steps, seq as u64);
        }
        assert_eq!(actor.mailbox.queued(), 0);
        assert!(!actor.mailbox.release_active_if_empty_owner(false));
        assert_eq!(actor.mailbox.allocated_chunks(), 1);
        assert_eq!(actor.mailbox.inner.growth_charged_bytes(), 0);
        assert_eq!(actor.account().used(), baseline);
    }
    handle.stop(pid).unwrap();

    // 2. Deny dynamic chunk allocation at a chunk boundary under a tight byte
    //    quota: the push must fail with a resource error without wedging the tail
    //    lock, and once quota frees up the boundary push must succeed.
    let tight_limits = Resources {
        bytes: 1 << 20,
        ..limits
    };
    let pid2 = handle.spawn(&module, tight_limits).unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid2).unwrap();
        for seq in 0..mailbox::MAILBOX_CHUNK_SIZE {
            let msg = envelope(
                actor,
                &drop_handler,
                &[],
                seq as u64,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(msg).unwrap();
        }
        assert_eq!(actor.mailbox.allocated_chunks(), 1);

        // Prepare the 9th envelope (which will cross onto chunk 1), then pin
        // almost all remaining process bytes so chunk allocation is denied.
        let ninth = envelope(
            actor,
            &drop_handler,
            &[],
            999,
            ListPayload::default(),
            BytePayload::default(),
            false,
            Reply::NONE,
        )
        .unwrap();
        let remaining = actor.account().limit().bytes - actor.account().used().bytes;
        let guard = actor
            .account()
            .reserve(Resources {
                bytes: remaining - 16,
                ..Resources::default()
            })
            .unwrap();
        assert!(matches!(
            actor.mailbox.push_checked(ninth),
            Err(RuntimeError::ResourceExhausted(detail))
                if detail.level == ResourceLevel::Process
                    && detail.dimension == crate::ResourceDimension::Bytes
        ));
        assert_eq!(actor.mailbox.allocated_chunks(), 1);

        // Release the quota pin: the tail lock must be clear and a fresh push
        // at the same boundary must allocate chunk 1 and succeed.
        drop(guard);
        let retry = envelope(
            actor,
            &drop_handler,
            &[],
            1000,
            ListPayload::default(),
            BytePayload::default(),
            false,
            Reply::NONE,
        )
        .unwrap();
        actor.mailbox.push(retry).unwrap();
        assert_eq!(actor.mailbox.allocated_chunks(), 2);
        for seq in 0..mailbox::MAILBOX_CHUNK_SIZE {
            assert_eq!(actor.mailbox.pop().max_steps, seq as u64);
        }
        assert_eq!(actor.mailbox.pop().max_steps, 1000);
        assert_eq!(actor.mailbox.queued(), 0);
    }
    handle.stop(pid2).unwrap();

    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn queued_messages_metric_tracks_pushes_pops_restores_and_retirement_without_scanning() {
    let (root, tenant, scheduler, pid) = mailbox_fixture(64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    assert_eq!(handle.metrics().queued_messages, 0);
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        for sequence in 1..=10u64 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
    }
    assert_eq!(handle.metrics().queued_messages, 10);
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        let first = actor.mailbox.pop_for_claim();
        assert_eq!(handle.shared.queue_gauge.total(), 9);
        actor.mailbox.restore(first);
        assert_eq!(handle.shared.queue_gauge.total(), 10);
        for _ in 0..4 {
            drop(actor.mailbox.pop());
        }
        assert_eq!(handle.shared.queue_gauge.total(), 6);
        // Retiring discards the rest and takes it out of the gauge.
        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
    }
    assert_eq!(handle.metrics().queued_messages, 0);
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn queued_messages_metric_leaves_the_gauge_when_a_mailbox_is_dropped_with_messages() {
    let (root, tenant, scheduler, pid) = mailbox_fixture(64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        for sequence in 1..=5u64 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
    }
    assert_eq!(handle.shared.queue_gauge.total(), 5);
    // Stopping the actor drops its mailbox together with the 5 queued messages.
    handle.stop(pid).unwrap();
    assert!(handle.drain(Duration::from_secs(5)).drained);
    assert_eq!(handle.shared.queue_gauge.total(), 0);
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

/// Builds a scheduler with one actor whose message quota is `messages`.
fn mailbox_fixture(messages: u64) -> (ResourceAccount, ResourceAccount, Scheduler, SchedulerPid) {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 4,
        messages: 4096,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 4,
            requests: 8,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let pid = scheduler
        .handle()
        .spawn(&module(), Resources { messages, ..limits })
        .unwrap();
    (root, tenant, scheduler, pid)
}

#[test]
fn rollback_does_not_grow_the_stash_or_lose_chunk_boundaries() {
    for burst in [1, 2, 3, 4, 7, 8, 9, 16] {
        let (root, tenant, scheduler, pid) = mailbox_fixture(burst);
        let handle = scheduler.handle();
        let module = module();
        let handler = module.handler("Drop").unwrap();
        {
            let mut state = handle.shared.lock();
            let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
            for _ in 0..10 {
                for sequence in 1..=burst {
                    let message = envelope(
                        actor,
                        &handler,
                        &[],
                        sequence,
                        ListPayload::default(),
                        BytePayload::default(),
                        false,
                        Reply::NONE,
                    )
                    .unwrap();
                    actor.mailbox.push(message).unwrap();
                }
                for sequence in 1..=burst {
                    let claimed = actor.mailbox.pop_for_claim();
                    let capacity = actor.mailbox.stash_capacity();
                    assert!(capacity <= CLAIM_PREFETCH.min(burst as usize));
                    actor.mailbox.restore(claimed);
                    assert_eq!(actor.mailbox.stash_capacity(), capacity);
                    assert_eq!(actor.mailbox.queued(), (burst + 1 - sequence) as usize);
                    assert_eq!(actor.mailbox.pop().max_steps, sequence);
                }
                assert_eq!(actor.account().used().messages, 0);
            }
        }
        drop((handle, scheduler, module, tenant));
        assert_eq!(root.used(), Resources::default());
    }
}

#[test]
fn queued_counts_each_message_once_while_the_owner_stages_a_prefetch_run() {
    let (root, tenant, scheduler, pid) = mailbox_fixture(64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    {
        let mut state = handle.shared.lock();
        let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
        for sequence in 1..=12u64 {
            let message = envelope(
                actor,
                &handler,
                &[],
                sequence,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push(message).unwrap();
        }
        assert_eq!(actor.mailbox.queued(), 12);
        assert!(!actor.mailbox.owner_is_empty());
        // The first pop moves a prefetch run into the private stash. Neither the
        // claimed message nor the staged ones may be counted twice or dropped.
        let first = actor.mailbox.pop_for_claim();
        assert_eq!(first.max_steps, 1);
        assert_eq!(actor.mailbox.queued(), 11);
        // Putting it back makes it queued again, and first in line.
        actor.mailbox.restore(first);
        assert_eq!(actor.mailbox.queued(), 12);
        for sequence in 1..=12u64 {
            assert_eq!(actor.mailbox.pop().max_steps, sequence);
            assert_eq!(actor.mailbox.queued(), 12 - sequence as usize);
        }
        assert!(actor.mailbox.owner_is_empty());
        assert_eq!(actor.account().used().messages, 0);
        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
    }
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn queued_never_exceeds_what_producers_pushed_minus_what_the_owner_popped() {
    use std::sync::atomic::AtomicUsize;
    const TOTAL: usize = 20_000;
    const WINDOW: usize = 32;
    let (root, tenant, scheduler, pid) = mailbox_fixture(WINDOW as u64);
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    let mailbox = {
        let state = handle.shared.lock();
        state
            .actor(handle.shared.identity, pid)
            .unwrap()
            .mailbox
            .clone()
    };
    let pushed = AtomicUsize::new(0);
    let popped = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Owner: pops everything that arrives.
        scope.spawn(|| {
            while popped.load(Ordering::Acquire) < TOTAL {
                if mailbox.queued() > 0 {
                    drop(mailbox.pop());
                    popped.fetch_add(1, Ordering::Release);
                } else {
                    std::hint::spin_loop();
                }
            }
        });
        // Observer: `queued` is `tail - popped`, so it can never exceed the
        // pushes finished after the read, minus the pops finished before it,
        // plus the one push that may be mid-flight.
        scope.spawn(|| {
            while !stop.load(Ordering::Acquire) {
                let popped_before = popped.load(Ordering::Acquire);
                let queued = mailbox.queued();
                let pushed_after = pushed.load(Ordering::Acquire);
                assert!(
                    queued <= pushed_after.saturating_sub(popped_before) + 1,
                    "queued {queued} > pushed {pushed_after} - popped {popped_before} + 1"
                );
            }
        });
        let mut count = 0;
        while count < TOTAL {
            if count - popped.load(Ordering::Acquire) >= WINDOW - 1 {
                std::hint::spin_loop();
                continue;
            }
            let state = handle.shared.lock();
            let actor = state.actor(handle.shared.identity, pid).unwrap();
            let message = envelope_checked(
                actor,
                &handler,
                &[],
                1,
                ListPayload::default(),
                BytePayload::default(),
                false,
                Reply::NONE,
            )
            .unwrap();
            actor.mailbox.push_checked(message).unwrap();
            drop(state);
            count += 1;
            pushed.store(count, Ordering::Release);
        }
        while popped.load(Ordering::Acquire) < TOTAL {
            std::hint::spin_loop();
        }
        stop.store(true, Ordering::Release);
    });
    assert_eq!(mailbox.queued(), 0);
    {
        let mut state = handle.shared.lock();
        let retired = state.retire(handle.shared.identity, pid).unwrap();
        retired.mailbox.retire_clear();
    }
    drop((mailbox, handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn idle_warm_table_retains_chunks_for_recent_actors_and_bounds_older_ones() {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 1_200,
        messages: 4_096,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 1_200,
            requests: 16,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    let module = module();
    let handler = module.handler("Drop").unwrap();
    let pids: Vec<_> = (0..1_100)
        .map(|_| handle.spawn(&module, limits).unwrap())
        .collect();
    for &pid in &pids {
        let mailbox = {
            let mut state = handle.shared.lock();
            let actor = state.actor_mut(handle.shared.identity, pid).unwrap();
            for sequence in 0..2 {
                let message = envelope(
                    actor,
                    &handler,
                    &[],
                    sequence,
                    ListPayload::default(),
                    BytePayload::default(),
                    false,
                    Reply::NONE,
                )
                .unwrap();
                actor.mailbox.push(message).unwrap();
            }
            assert_eq!(actor.mailbox.pop().max_steps, 0);
            assert_eq!(actor.mailbox.pop().max_steps, 1);
            assert!(!actor.mailbox.release_active_if_empty_owner(false));
            actor.mailbox.clone()
        };
        handle.shared.cool_mailbox(0, &mailbox);
    }
    let retained = {
        let state = handle.shared.lock();
        pids.iter()
            .filter(|&&pid| {
                state
                    .actor(handle.shared.identity, pid)
                    .unwrap()
                    .mailbox
                    .allocated_chunks()
                    == 1
            })
            .count()
    };
    assert_eq!(retained, 1_024);
    drop((handle, scheduler, module, tenant));
    assert_eq!(root.used(), Resources::default());
}
