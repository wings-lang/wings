//! Pure-memory Miri-safe tests for lock-free scheduler primitives:
//! chunked MPSC mailboxes, RCU `FastSlot` reclamation, intrusive ready queues,
//! and multi-worker `RunQueues` without spawning OS scheduler worker threads.

use super::*;
use crate::scheduler::ready::IntrusiveReadyQueue;

struct PureMailboxHarness {
    runtime: ResourceAccount,
    tenant: ResourceAccount,
    shared: Arc<MailboxShared>,
    module: ScalarModule,
}

impl PureMailboxHarness {
    fn new(capacity: usize) -> Self {
        let limits = Resources {
            bytes: 16 << 20,
            processes: capacity as u64 + 8,
            messages: 512,
            requests: 64,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let replies = ReplyTable::new(&tenant, 16).unwrap();
        let gauge = queue_gauge::QueueGauge::new();
        let slot_pool = Arc::new(slot_pool::SlotPool::new(&tenant, capacity).unwrap());
        let shared = Arc::new(MailboxShared {
            scheduler_id: 1,
            replies,
            gauge,
            slot_pool,
            contention_observation: None,
            transfer_budget: crate::MessageTransferBudget::default(),
            map_hash_seed: None,
        });
        let module = super::module();
        Self {
            runtime,
            tenant,
            shared,
            module,
        }
    }

    fn mailbox(&self, slot: u32, generation: u32) -> SharedMailbox {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 1,
            messages: 512,
            requests: 16,
        };
        let account = self.tenant.process_accounted(limits).unwrap();
        let pid = SchedulerPid {
            scheduler: 1,
            slot,
            generation,
        };
        SharedMailbox::new(
            pid,
            self.module.clone(),
            account,
            self.shared.clone(),
            MailboxInit {
                image: None,
                template_state: Some(0),
                committed_state: Some(0),
                prefetch_limit: CLAIM_PREFETCH,
                heap_records: None,
                actor_charge_bytes: 0,
            },
        )
    }

    fn teardown(self) {
        let Self {
            runtime,
            tenant,
            shared,
            module,
        } = self;
        drop(shared);
        drop(module);
        drop(tenant);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn miri_mailbox_mpsc_chunks_prefetch_restore_detach_and_drop_drain() {
    let harness = PureMailboxHarness::new(16);
    let mailbox = harness.mailbox(0, 1);
    let drop_handler = harness.module.handler("Drop").unwrap();
    let closed = AtomicBool::new(false);

    let producers = if cfg!(miri) { 2 } else { 4 };
    let per_producer = if cfg!(miri) { 20 } else { 64 };
    let total = producers * per_producer;

    std::thread::scope(|scope| {
        for _ in 0..producers {
            let mailbox = &mailbox;
            let closed = &closed;
            let handler = &drop_handler;
            scope.spawn(move || {
                for _ in 0..per_producer {
                    assert!(
                        mailbox
                            .try_send_scalar(closed, handler, &[], 64)
                            .unwrap()
                            .is_some()
                    );
                }
            });
        }
    });

    assert_eq!(mailbox.queued(), total);
    assert!(mailbox.allocated_chunks() >= 2);

    // Exercise pop + prefetch into private stash + restore back to front.
    let first = mailbox.pop_for_claim();
    mailbox.restore(first);
    assert_eq!(mailbox.queued(), total);

    for _ in 0..total {
        let env = mailbox.pop();
        assert_eq!(env.handler_index(), drop_handler.index);
    }
    assert_eq!(mailbox.queued(), 0);
    // Empty mailbox releases `active_or_queued` and returns `false` (no new arrivals).
    assert!(!mailbox.release_active_if_empty_owner(false));
    assert!(!mailbox.release_active_if_empty_owner(true));

    // Push across another chunk boundary after cold detach, then leave messages unpopped to
    // exercise `SharedMailboxInner::drop` draining slots, chunks, and spare chunk cleanly.
    for _ in 0..(MAILBOX_CHUNK_SIZE + 3) {
        assert!(
            mailbox
                .try_send_scalar(&closed, &drop_handler, &[], 64)
                .unwrap()
                .is_some()
        );
    }
    let _ = mailbox.pop();
    assert_eq!(mailbox.queued(), MAILBOX_CHUNK_SIZE + 2);

    drop(mailbox);
    assert_eq!(harness.shared.gauge.total(), 0);
    harness.teardown();
}

#[test]
fn miri_fast_slot_rcu_concurrent_readers_and_reclaim() {
    let harness = PureMailboxHarness::new(16);
    let slot = FastSlot::default();
    let initial = harness.mailbox(1, 1);
    assert!(slot.set(1, &initial).is_none());

    let rounds = if cfg!(miri) { 12 } else { 200 };
    let done = AtomicBool::new(false);

    std::thread::scope(|scope| {
        let slot_ref = &slot;
        let done_ref = &done;
        let reader = scope.spawn(move || {
            let mut observed = 0usize;
            while !done_ref.load(Ordering::Acquire) {
                for generation in 1..=(rounds as u32 + 1) {
                    if let Some(slot_id) =
                        slot_ref.with_mailbox(generation, None, |mb| mb.inner.slot)
                    {
                        assert_eq!(slot_id, 1);
                        observed += 1;
                    }
                }
                std::thread::yield_now();
            }
            observed
        });

        for generation in 2..=(rounds as u32 + 1) {
            let next = harness.mailbox(1, generation);
            let detached = slot.set(generation, &next);
            if let Some(old) = detached {
                old.reclaim(None);
            }
            drop(next);
            std::thread::yield_now();
        }
        done.store(true, Ordering::Release);
        let _ = reader.join().unwrap();
    });

    slot.clear(None);
    drop(slot);
    drop(initial);
    harness.teardown();
}

#[test]
fn miri_intrusive_ready_queue_fifo_remove_and_drop() {
    let harness = PureMailboxHarness::new(16);
    let mailboxes: Vec<SharedMailbox> = (0..6).map(|i| harness.mailbox(i as u32, 1)).collect();
    let mut queue = IntrusiveReadyQueue::new();

    queue.push_back(mailboxes[0].clone());
    queue.push_back(mailboxes[1].clone());
    queue.push_back(mailboxes[2].clone());
    queue.push_front(mailboxes[3].clone());
    assert_eq!(queue.len(), 4);

    // Order is [3, 0, 1, 2]. Remove middle (0), tail (2), absent (5), and head by slot (3).
    let mid = queue
        .remove_mailbox(Arc::as_ptr(&mailboxes[0].inner))
        .expect("remove middle");
    assert_eq!(mid.inner.slot, 0);
    let tail = queue
        .remove_mailbox(Arc::as_ptr(&mailboxes[2].inner))
        .expect("remove tail");
    assert_eq!(tail.inner.slot, 2);
    assert!(
        queue
            .remove_mailbox(Arc::as_ptr(&mailboxes[5].inner))
            .is_none()
    );
    let head = queue.remove_slot(3).expect("remove head by slot");
    assert_eq!(head.inner.slot, 3);
    assert_eq!(queue.len(), 1);

    let last = queue.pop_front().expect("pop remaining");
    assert_eq!(last.inner.slot, 1);
    assert!(queue.pop_front().is_none());

    // Leave items in queue on drop to exercise intrusive Drop reclamation.
    queue.push_back(mailboxes[4].clone());
    queue.push_back(mailboxes[5].clone());
    drop(queue);
    drop((mid, tail, head, last, mailboxes));
    harness.teardown();
}

#[test]
fn miri_run_queues_push_steal_and_directed_remove() {
    let harness = PureMailboxHarness::new(16);
    let queues = ready::RunQueues::new(2).unwrap();
    let mailboxes: Vec<SharedMailbox> = (0..6).map(|i| harness.mailbox(i as u32, 1)).collect();

    queues.push_and_wake(0, mailboxes[0].clone());
    queues.push_request_and_wake(0, mailboxes[1].clone());
    queues.push_and_wake(1, mailboxes[2].clone());
    queues.push_and_wake(1, mailboxes[3].clone());
    queues.push_and_wake(1, mailboxes[4].clone());
    queues.push_and_wake(1, mailboxes[5].clone());

    queues.remove_ready_mailbox(&mailboxes[1]);
    queues.remove_ready_mailbox(&mailboxes[4]);
    queues.remove_ready_mailbox(&mailboxes[4]);

    let mut popped = Vec::new();
    while let Some(slot) = queues.pop_ready_slot(0) {
        popped.push(slot as u32);
    }
    while let Some(slot) = queues.pop_ready_slot(1) {
        popped.push(slot as u32);
    }
    popped.sort_unstable();
    assert_eq!(popped, vec![0, 2, 3, 5]);

    drop((queues, mailboxes));
    harness.teardown();
}
