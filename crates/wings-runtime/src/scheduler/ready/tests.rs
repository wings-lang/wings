use super::*;

struct MailboxFixture {
    runtime: ResourceAccount,
    tenant: ResourceAccount,
    scheduler: Scheduler,
    handle: SchedulerHandle,
    module: ScalarModule,
    mailboxes: Vec<SharedMailbox>,
}

impl MailboxFixture {
    fn new(count: usize) -> Self {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 32,
            messages: 64,
            requests: 32,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 1,
                capacity: count + 4,
                requests: 16,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let handle = scheduler.handle();
        let module = crate::tests::module();
        let mailboxes = (0..count)
            .map(|_| {
                let pid = handle.spawn(&module, limits).unwrap();
                let state = handle.shared.lock();
                (*state.actor(handle.shared.identity, pid).unwrap().mailbox).clone()
            })
            .collect();
        Self {
            runtime,
            tenant,
            scheduler,
            handle,
            module,
            mailboxes,
        }
    }

    fn teardown(self) {
        let MailboxFixture {
            runtime,
            tenant,
            scheduler,
            handle,
            module,
            mailboxes,
        } = self;
        drop(mailboxes);
        drop(handle);
        drop(scheduler);
        drop(module);
        drop(tenant);
        assert_eq!(runtime.used(), Resources::default());
    }
}

fn empty_out() -> [Option<SharedMailbox>; MAX_STEAL_BATCH] {
    std::array::from_fn(|_| None)
}

#[test]
fn push_batch_covers_empty_fast_slot_and_overflow_paths() {
    let mut fx = MailboxFixture::new(6);
    let queues = RunQueues::new(1).unwrap();
    let q = &queues.queues[0];
    let mask = &queues.ready_mask;
    let bit = 1u32;

    let mut empty: [Option<SharedMailbox>; 1] = [None];
    q.push_batch(&mut empty, mask, bit);
    assert!(q.is_empty());

    let mut first = [Some(fx.mailboxes.remove(0)), Some(fx.mailboxes.remove(0))];
    q.push_batch(&mut first, mask, bit);
    assert_eq!(q.queue_len.load(Ordering::Acquire), 1);
    assert_eq!(q.len(Ordering::Acquire), 2);

    let mut third = [Some(fx.mailboxes.remove(0))];
    q.push_batch(&mut third, mask, bit);
    assert_eq!(q.queue_len.load(Ordering::Acquire), 2);
    assert_eq!(q.len(Ordering::Acquire), 3);

    while q.pop(&queues, bit).is_some() {}
    assert!(q.is_empty());
    assert_eq!(q.queue_len.load(Ordering::Acquire), 0);

    q.push(fx.mailboxes.remove(0), mask, bit);
    assert_eq!(q.len(Ordering::Acquire), 1);
    let mut failed = [Some(fx.mailboxes.remove(0)), Some(fx.mailboxes.remove(0))];
    q.push_batch(&mut failed, mask, bit);
    assert_eq!(q.queue_len.load(Ordering::Acquire), 2);
    assert_eq!(q.len(Ordering::Acquire), 3);

    while q.pop(&queues, bit).is_some() {}
    assert!(q.is_empty());
    drop(queues);
    fx.teardown();
}

#[test]
fn try_steal_batch_takes_fast_slot_then_half_of_overflow_queue() {
    let mut fx = MailboxFixture::new(8);
    let queues = RunQueues::new(1).unwrap();
    let q = &queues.queues[0];
    let mask = &queues.ready_mask;
    let bit = 1u32;

    q.push(fx.mailboxes.remove(0), mask, bit);
    for _ in 0..6 {
        q.push_overflow(fx.mailboxes.remove(0), mask, bit);
    }
    assert_eq!(q.queue_len.load(Ordering::Acquire), 6);
    q.active.store(1, Ordering::Release);

    let mut out = empty_out();
    assert_eq!(q.try_steal_batch(&mut out, mask, bit), 4);
    assert_eq!(out.iter().filter(|slot| slot.is_some()).count(), 4);
    assert_eq!(q.queue_len.load(Ordering::Acquire), 3);
    drop(out);

    let mut out = empty_out();
    assert_eq!(q.try_steal_batch(&mut out, mask, bit), 1);
    assert_eq!(q.queue_len.load(Ordering::Acquire), 2);
    drop(out);
    drop(queues);
    fx.teardown();
}

#[test]
fn directed_remove_ready_mailbox_preserves_unrelated_actors_and_handles_stolen_fallback() {
    let mut fx = MailboxFixture::new(5);
    let queues = RunQueues::new(2).unwrap();

    // Push m0 on worker 0 (fast_slot), m1 on worker 1 (fast_slot), m2 on worker 1 (overflow),
    // and m3 on worker 0 (request_slot).
    let m0 = fx.mailboxes.remove(0);
    let m1 = fx.mailboxes.remove(0);
    let m2 = fx.mailboxes.remove(0);
    let m3 = fx.mailboxes.remove(0);
    let m4 = fx.mailboxes.remove(0);

    queues.push_and_wake(0, m0.clone());
    queues.push_request_and_wake(0, m3.clone());
    queues.push_and_wake(1, m1.clone());
    queues.push_and_wake(1, m2.clone());
    assert_eq!(m0.queued_worker_hint(), Some(0));
    assert_eq!(m3.queued_worker_hint(), Some(0));
    assert_eq!(m1.queued_worker_hint(), Some(1));
    assert_eq!(m2.queued_worker_hint(), Some(1));

    // Directed removal of `m2` from worker 1's overflow list must not disturb `m0`, `m1`, or `m3`.
    queues.remove_ready_mailbox(&m2);
    assert_eq!(queues.local_len(1), 1);
    assert_eq!(queues.local_len(0), 2);
    assert_eq!(
        queues.queues[1].fast_slot.load(Ordering::Acquire),
        Arc::as_ptr(&m1.inner) as *mut SharedMailboxInner
    );

    // Simulate stale hint (e.g., concurrently migrated to worker 0 without updating hint):
    // `m4` lives on worker 0, while its hint falsely points to worker 1.
    queues.push_and_wake(0, m4.clone());
    m4.set_queued_worker(1);
    queues.remove_ready_mailbox(&m4);
    assert_eq!(queues.local_len(0), 2);
    assert_eq!(queues.local_len(1), 1);

    // Directed removal of `m3` from worker 0's `request_slot` leaves `m0` untouched in `fast_slot`.
    queues.remove_ready_mailbox(&m3);
    assert_eq!(queues.local_len(0), 1);
    assert_eq!(
        queues.queues[0].fast_slot.load(Ordering::Acquire),
        Arc::as_ptr(&m0.inner) as *mut SharedMailboxInner
    );

    // Drain remaining mailboxes cleanly.
    queues.remove_ready_mailbox(&m0);
    queues.remove_ready_mailbox(&m1);
    assert!(queues.is_empty(0));
    assert!(queues.is_empty(1));
    assert_eq!(queues.ready_mask.load(Ordering::Acquire) & 0b11, 0);

    drop((m0, m1, m2, m3, m4, queues));
    fx.teardown();
}

#[test]
fn try_steal_batch_lifo_fallback_and_threshold_one_clear() {
    let mut fx = MailboxFixture::new(3);
    let queues = RunQueues::new(1).unwrap();
    let q = &queues.queues[0];
    let mask = &queues.ready_mask;
    let bit = 1u32;

    let lifo_raw = Arc::into_raw(fx.mailboxes[0].inner.clone()) as *mut SharedMailboxInner;
    q.lifo_slot.store(lifo_raw, Ordering::Release);
    q.push_overflow(fx.mailboxes.remove(1), mask, bit);
    q.lock.lock();
    let mut out = empty_out();
    assert_eq!(q.try_steal_batch(&mut out, mask, bit), 1);
    assert!(out[0].is_some());
    q.lock.unlock();
    drop(out);
    drop(queues);

    let mut queues = RunQueues::new(1).unwrap();
    Arc::get_mut(&mut queues).unwrap().queues[0].steal_threshold = 1;
    let q = &queues.queues[0];
    q.push(fx.mailboxes.remove(0), &queues.ready_mask, bit);
    assert_ne!(queues.ready_mask.load(Ordering::Acquire) & bit, 0);
    let mut out = empty_out();
    assert_eq!(q.try_steal_batch(&mut out, &queues.ready_mask, bit), 1);
    assert_eq!(queues.ready_mask.load(Ordering::Acquire) & bit, 0);
    drop(out);
    drop(queues);
    fx.teardown();
}

#[test]
fn remove_slot_and_priority_paths_cover_request_slot_and_clear_ready() {
    let mut fx = MailboxFixture::new(2);
    let queues = RunQueues::new(1).unwrap();
    let q = &queues.queues[0];
    let mask = &queues.ready_mask;
    let bit = 1u32;

    let mailbox = fx.mailboxes.remove(0);
    let slot = mailbox.inner.slot as usize;
    assert!(q.try_push_request(mailbox).is_ok());
    assert_eq!(q.steal_priority(), usize::MAX);
    let (removed, requeued) = q.remove_slot(slot, mask, bit);
    assert!(removed.is_some());
    assert!(!requeued);
    drop(removed);
    assert_eq!(q.steal_priority(), 0);

    q.push_overflow(fx.mailboxes.remove(0), mask, bit);
    assert!(!q.clear_ready_if_empty(mask, bit));
    assert_ne!(mask.load(Ordering::Acquire) & bit, 0);

    drop(queues);
    fx.teardown();
}
