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
fn try_steal_batch_lifo_fallback_and_threshold_one_clear() {
    let mut fx = MailboxFixture::new(3);
    let queues = RunQueues::new(1).unwrap();
    let q = &queues.queues[0];
    let mask = &queues.ready_mask;
    let bit = 1u32;

    let lifo_raw = Arc::into_raw(fx.mailboxes[0].inner.clone()) as *mut SharedMailboxInner;
    q.lifo_slot.store(lifo_raw, Ordering::Release);
    q.push_overflow(fx.mailboxes.remove(1), mask, bit);
    q.lock.store(true, Ordering::Release);
    let mut out = empty_out();
    assert_eq!(q.try_steal_batch(&mut out, mask, bit), 1);
    assert!(out[0].is_some());
    q.lock.store(false, Ordering::Release);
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
