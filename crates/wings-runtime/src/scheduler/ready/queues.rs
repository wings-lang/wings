use super::*;

enum WakeSource {
    Send,
    Request(Option<usize>),
    Worker(usize),
}

pub(in crate::scheduler) struct RunQueues {
    pub(super) queues: Box<[WorkerRunQueue]>,
    pub(in crate::scheduler) ready_mask: CachePadded<AtomicU32>,
    request_hints: AtomicU32,
    pub(in crate::scheduler) clock: Arc<clock::SchedulerClock>,
    pub(in crate::scheduler) next_timer_ns: AtomicU64,
    timer_epoch: AtomicU64,
    pub(in crate::scheduler) maintain_retry_ns: AtomicU64,
    pub(in crate::scheduler) maintain_epoch: AtomicU64,
    pub(in crate::scheduler) maintain_retry_step: AtomicU32,
    pub(in crate::scheduler) draining: AtomicBool,
    pub(in crate::scheduler) closed: AtomicBool,
    rejections: RejectionCounters,
    pub(in crate::scheduler) changed: WorkerWakeHub,
    drain_wait: (std::sync::Mutex<()>, std::sync::Condvar),
}

impl RunQueues {
    #[cfg(test)]
    pub(in crate::scheduler) fn new(workers: usize) -> Result<Arc<Self>, String> {
        Self::with_clock(workers, Arc::new(clock::SchedulerClock::new(false)))
    }

    pub(in crate::scheduler) fn with_clock(
        workers: usize,
        clock: Arc<clock::SchedulerClock>,
    ) -> Result<Arc<Self>, String> {
        let mut queues = Vec::new();
        queues
            .try_reserve_exact(workers)
            .map_err(|_| "scheduler run queue vector allocation failed")?;
        let steal_threshold = match workers {
            0..=2 => 2,
            3..=4 => WAKE_PEER_THRESHOLD,
            _ => 4 * MAX_STEAL_BATCH,
        };
        for _ in 0..workers {
            queues.push(WorkerRunQueue::new(steal_threshold));
        }
        Ok(Arc::new(Self {
            queues: queues.into_boxed_slice(),
            ready_mask: CachePadded(AtomicU32::new(0)),
            request_hints: AtomicU32::new(0),
            clock,
            next_timer_ns: AtomicU64::new(u64::MAX),
            timer_epoch: AtomicU64::new(0),
            maintain_retry_ns: AtomicU64::new(u64::MAX),
            maintain_epoch: AtomicU64::new(0),
            maintain_retry_step: AtomicU32::new(0),
            draining: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            rejections: RejectionCounters::default(),
            changed: WorkerWakeHub::new(),
            drain_wait: (std::sync::Mutex::new(()), std::sync::Condvar::new()),
        }))
    }

    #[inline]
    pub(in crate::scheduler) fn add_completed(&self, worker: usize, count: u64) {
        if let Some(queue) = self.queues.get(worker) {
            let counter = &queue.completed_messages.0;
            counter.store(counter.load(Ordering::Relaxed) + count, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn inc_failed(&self, worker: usize) {
        if let Some(queue) = self.queues.get(worker) {
            queue.failed_messages.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    #[inline]
    pub(in crate::scheduler) fn inc_rejected(&self) {
        self.rejections.inc_total();
    }

    #[inline]
    pub(in crate::scheduler) fn inc_rejected_reason(&self, error: crate::RuntimeError) {
        self.rejections.record(error);
    }

    #[inline]
    pub(in crate::scheduler) fn rejection_metrics(&self) -> crate::RejectionMetrics {
        self.rejections.snapshot()
    }

    #[inline]
    pub(in crate::scheduler) fn total_completed(&self) -> u64 {
        self.queues
            .iter()
            .map(|q| q.completed_messages.0.load(Ordering::Relaxed))
            .sum()
    }

    #[inline]
    pub(in crate::scheduler) fn total_failed(&self) -> u64 {
        self.queues
            .iter()
            .map(|q| q.failed_messages.load(Ordering::Relaxed))
            .sum()
    }

    #[inline]
    pub(in crate::scheduler) fn total_rejected(&self) -> u64 {
        self.rejections.total()
    }

    #[inline]
    pub(in crate::scheduler) fn worker_count(&self) -> usize {
        self.queues.len()
    }

    #[inline]
    pub(in crate::scheduler) fn warm_mailbox_state(
        &self,
        worker: usize,
    ) -> (&[AtomicU64], &std::sync::atomic::AtomicU16) {
        let q = &self.queues[worker];
        (&q.warm_mailboxes, &q.warm_dirty_chunks)
    }

    #[inline]
    pub(in crate::scheduler) fn elapsed_ms(&self) -> u64 {
        self.clock.elapsed_ms()
    }

    #[inline]
    pub(in crate::scheduler) fn total_active(&self) -> usize {
        self.queues
            .iter()
            .map(|q| q.active.load(Ordering::Acquire) as usize)
            .sum()
    }

    #[inline]
    fn encode_deadline(&self, deadline: Option<Instant>) -> u64 {
        match deadline {
            Some(deadline) => deadline
                .saturating_duration_since(self.clock.epoch())
                .as_nanos()
                .min((u64::MAX - 1) as u128) as u64,
            None => u64::MAX,
        }
    }

    #[inline]
    pub(in crate::scheduler) fn timer_epoch(&self) -> u64 {
        self.timer_epoch.load(Ordering::SeqCst)
    }

    /// Publishes a newly inserted deadline without rescanning all shards.
    /// Returns `true` if `deadline` became strictly earlier than the previous
    /// global deadline.
    #[inline]
    pub(in crate::scheduler) fn publish_earlier_timer(&self, deadline: Instant) -> bool {
        self.publish_earlier_ns(self.encode_deadline(Some(deadline)))
    }

    #[inline]
    fn publish_earlier_ns(&self, next: u64) -> bool {
        self.timer_epoch.fetch_add(1, Ordering::SeqCst);
        let prev = self.next_timer_ns.fetch_min(next, Ordering::SeqCst);
        next < prev
    }

    /// Publishes a rescanned global deadline only if no concurrent insertion
    /// bumped `timer_epoch` in the meantime. Returns `false` if the caller
    /// should rescan and retry.
    #[inline]
    pub(in crate::scheduler) fn publish_next_timer_checked(
        &self,
        expected_epoch: u64,
        deadline: Option<Instant>,
    ) -> bool {
        let next = self.encode_deadline(deadline);
        let cur = self.next_timer_ns.load(Ordering::Acquire);
        if next < cur {
            if self.publish_earlier_ns(next) {
                self.changed.wake_one_other(0);
            }
            return true;
        }
        if next == cur {
            return self.timer_epoch.load(Ordering::SeqCst) == expected_epoch;
        }
        if self.timer_epoch.load(Ordering::SeqCst) != expected_epoch {
            return false;
        }
        if self
            .next_timer_ns
            .compare_exchange(cur, next, Ordering::SeqCst, Ordering::Acquire)
            .is_err()
        {
            return false;
        }
        self.timer_epoch.load(Ordering::SeqCst) == expected_epoch
    }

    #[inline]
    pub(in crate::scheduler) fn timer_due(&self) -> bool {
        let next = self.next_timer_ns.load(Ordering::Acquire);
        next != u64::MAX && self.elapsed_ns() >= next
    }

    #[inline]
    pub(in crate::scheduler) fn timer_due_now(&self) -> Option<Instant> {
        let next = self.next_timer_ns.load(Ordering::Acquire);
        if next == u64::MAX {
            return None;
        }
        let now = self.clock.now();
        (self.clock.elapsed_ns_at(now) >= next).then_some(now)
    }

    #[inline]
    pub(in crate::scheduler) fn timer_due_at(&self, now: Instant) -> bool {
        let next = self.next_timer_ns.load(Ordering::Acquire);
        next != u64::MAX && self.clock.elapsed_ns_at(now) >= next
    }

    #[inline]
    pub(in crate::scheduler) fn next_timer_wait(&self, default: Duration) -> Option<Duration> {
        let next = self.next_timer_ns.load(Ordering::SeqCst);
        if next == u64::MAX {
            return Some(default);
        }
        let now = self.elapsed_ns();
        if now >= next {
            None
        } else if self.clock.is_virtual() {
            Some(default)
        } else {
            Some(Duration::from_nanos(next - now).min(default))
        }
    }

    #[inline]
    fn elapsed_ns(&self) -> u64 {
        self.clock.elapsed_ns()
    }

    #[inline]
    pub(in crate::scheduler) fn is_empty(&self, worker: usize) -> bool {
        self.queues[worker].is_empty()
    }

    #[inline]
    pub(in crate::scheduler) fn is_empty_seqcst(&self, worker: usize) -> bool {
        self.queues[worker].is_empty_seqcst()
    }

    #[inline]
    pub(in crate::scheduler) fn local_len(&self, worker: usize) -> usize {
        self.queues[worker].len(Ordering::Acquire)
    }

    #[inline]
    pub(in crate::scheduler) fn request_waiting(&self, worker: usize) -> bool {
        self.queues[worker].is_urgent()
    }

    #[inline]
    pub(in crate::scheduler) fn inc_active(&self, worker: usize) {
        let atomic = &self.queues[worker].active;
        atomic.store(atomic.load(Ordering::Relaxed) + 1, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::scheduler) fn dec_active(&self, worker: usize) {
        let atomic = &self.queues[worker].active;
        let next = atomic.load(Ordering::Relaxed).saturating_sub(1);
        atomic.store(next, Ordering::Release);
        if next == 0 && self.draining.load(Ordering::Acquire) {
            self.notify_drain();
        }
    }

    pub(in crate::scheduler) fn notify_drain(&self) {
        let _guard = self
            .drain_wait
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.drain_wait.1.notify_all();
    }

    pub(in crate::scheduler) fn wait_drain_tick(&self, timeout: Duration) {
        let guard = self
            .drain_wait
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = self.drain_wait.1.wait_timeout(guard, timeout);
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn set_active(&self, worker: usize, value: u32) {
        self.queues[worker].active.store(value, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::scheduler) fn is_solo_awake(&self, worker: usize) -> bool {
        let workers = self.queues.len();
        if workers <= 1 {
            return true;
        }
        let all = if workers >= 32 {
            u32::MAX
        } else {
            (1u32 << workers) - 1
        };
        let others = all & !(1u32 << worker);
        (self.changed.parked_mask() & others) == others
    }

    pub(in crate::scheduler) fn push_and_wake(&self, worker: usize, mailbox: SharedMailbox) {
        let bit = 1u32 << worker;
        let (was_empty, congested) = self.queues[worker].push(mailbox, &self.ready_mask, bit);
        if was_empty {
            self.changed.wake_bits_seqcst(bit);
        }
        if congested {
            self.changed.wake_one_other_seqcst(bit);
        }
    }

    pub(in crate::scheduler) fn observe_slice(&self, worker: usize, elapsed: Duration) {
        if self.queues.len() <= 4 {
            return;
        }
        let queue = &self.queues[worker];
        let slow = elapsed >= Duration::from_micros(4);
        let sustained = slow && queue.previous_slow.load(Ordering::Relaxed);
        queue.previous_slow.store(slow, Ordering::Relaxed);
        if sustained && (4..queue.steal_threshold).contains(&queue.ordinary_len(Ordering::Relaxed))
        {
            self.share_backlog(worker);
        }
    }

    #[cold]
    fn share_backlog(&self, worker: usize) {
        let parked = self.changed.parked_mask() & !(1 << worker);
        let peer = parked.trailing_zeros() as usize;
        let Some(target) = self.queues.get(peer).filter(|queue| queue.load() == 0) else {
            return;
        };
        let mut batch = [const { None }; MAX_STEAL_BATCH];
        let count =
            self.queues[worker].take_ordinary_batch(&mut batch, &self.ready_mask, 1 << worker);
        if count != 0 {
            target.push_batch(&mut batch[..count], &self.ready_mask, 1 << peer);
            self.changed.wake_bits_seqcst(1 << peer);
        }
    }

    fn push_lifo_and_wake(&self, worker: usize, mailbox: SharedMailbox) {
        let bit = 1u32 << worker;
        let (was_empty, congested) = self.queues[worker].push_lifo(mailbox, &self.ready_mask, bit);
        if was_empty {
            self.changed.wake_bits_seqcst(bit);
        }
        if congested {
            self.changed.wake_one_other_seqcst(bit);
        }
    }

    pub(in crate::scheduler) fn push_request_and_wake(
        &self,
        worker: usize,
        mailbox: SharedMailbox,
    ) {
        let queue = &self.queues[worker];
        if let Err(mailbox) = queue.try_push_request(mailbox) {
            return self.push_and_wake(worker, mailbox);
        }
        let bit = 1u32 << worker;
        WorkerRunQueue::publish_ready(&self.ready_mask, bit);
        if self.queues.len() > 1 {
            self.request_hints.fetch_or(bit, Ordering::Release);
        }
        self.changed.wake_bits_seqcst(bit);
        if queue.active.load(Ordering::Relaxed) > 0
            && (queue.previous_slow.load(Ordering::Relaxed) || self.is_solo_awake(worker))
        {
            self.changed.wake_one_other_seqcst(bit);
        }
    }

    #[inline]
    pub(super) fn help_request(&self, own_bit: u32) -> Option<SharedMailbox> {
        let peers = self.request_hints.load(Ordering::Relaxed) & !own_bit;
        if peers == 0 {
            return None;
        }
        let peer = peers.trailing_zeros() as usize;
        let bit = 1 << peer;
        if self.request_hints.fetch_and(!bit, Ordering::Acquire) & bit == 0 {
            return None;
        }
        self.queues[peer].take_request()
    }

    pub(in crate::scheduler) fn push_deferred(
        &self,
        worker: usize,
        mailbox: SharedMailbox,
    ) -> WakeSignal {
        let bit = 1u32 << worker;
        let (_, congested) = self.queues[worker].push(mailbox, &self.ready_mask, bit);
        if congested {
            WakeSignal::ALL
        } else {
            WakeSignal::worker(worker)
        }
    }

    #[inline]
    pub(in crate::scheduler) fn has_stealable(&self, worker: usize) -> bool {
        let mut mask =
            self.ready_mask.load(Ordering::Acquire) & !(1u32 << worker) & !WAKE_GLOBAL_BIT;
        while mask != 0 {
            let other = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if let Some(queue) = self.queues.get(other)
                && (queue.is_urgent()
                    || queue.ordinary_len(Ordering::Relaxed) >= queue.steal_threshold)
            {
                return true;
            }
        }
        false
    }

    /// Lock-free (wrt global `Mutex<State>`) enqueue for a fast-pushed mailbox
    /// whose producer transitioned `active_or_queued` from `false` to `true`.
    pub(in crate::scheduler) fn enqueue_fast_pushed(&self, mailbox: SharedMailbox) {
        self.enqueue_pushed_inner(WakeSource::Send, mailbox);
    }

    pub(in crate::scheduler) fn enqueue_request_pushed(
        &self,
        mailbox: SharedMailbox,
        lookup: Option<&SharedMailbox>,
    ) {
        let origin = LocalWorker::request_origin(mailbox.inner.pid(), lookup);
        self.enqueue_pushed_inner(WakeSource::Request(origin), mailbox);
    }

    /// Lock-free enqueue for an in-runtime actor-to-actor send originating from
    /// `origin_worker`: when routed back to `origin_worker`, places the newly
    /// woken actor into the bounded LIFO slot for L1 cache locality.
    pub(in crate::scheduler) fn enqueue_lifo_pushed(
        &self,
        origin_worker: usize,
        mailbox: SharedMailbox,
    ) {
        self.enqueue_pushed_inner(WakeSource::Worker(origin_worker), mailbox);
    }

    fn enqueue_pushed_inner(&self, source: WakeSource, mailbox: SharedMailbox) {
        if self.closed.load(Ordering::Acquire) || mailbox.is_retired() || mailbox.is_stopping() {
            let exec = mailbox.exec_lock();
            if exec.owner().is_none() && !exec.queued() {
                mailbox.set_active_or_queued(false);
            }
            return;
        }
        // `try_push_fast` exclusively won the `active_or_queued: false -> true`
        // transition, but that atomic does not synchronize with the
        // control-plane `exec.queued` marker a `State::enqueue` /
        // `finish_enqueue` push sets, nor with a concurrent ownership change.
        // Without coordinating on `exec_lock` here the same mailbox node can be
        // linked into a run queue twice (once by this winner, once by the
        // control plane or a worker release) — corrupting the intrusive
        // `next_ready` list. Validate and mark under `exec_lock` so the
        // queueing transition is exactly-once across every enqueue path.
        let last_worker = {
            let mut exec = mailbox.exec_lock();
            if self.closed.load(Ordering::Acquire)
                || exec.retired()
                || mailbox.is_stopping()
                || exec.queued()
                || exec.owner().is_some()
            {
                if exec.owner().is_none()
                    && !exec.queued()
                    && !exec.retired()
                    && !mailbox.is_stopping()
                {
                    mailbox.set_active_or_queued(false);
                }
                return;
            }
            exec.set_queued(true);
            exec.last_worker()
        };
        let slot_index = mailbox.inner.slot as usize;
        let worker = match source {
            WakeSource::Request(Some(origin)) => origin,
            WakeSource::Request(None) => self.select_worker(slot_index, last_worker, false),
            _ => self.select_worker(slot_index, last_worker, true),
        };
        match source {
            WakeSource::Worker(origin) if origin == worker => {
                self.push_lifo_and_wake(worker, mailbox);
            }
            WakeSource::Request(_) => {
                self.push_request_and_wake(worker, mailbox);
            }
            _ => self.push_and_wake(worker, mailbox),
        }
    }

    /// Enqueue a mailbox from the control plane (`State::enqueue`), returning
    /// a `WakeSignal` to fire after `Mutex<State>` is released.
    pub(in crate::scheduler) fn enqueue_mailbox(&self, mailbox: SharedMailbox) -> WakeSignal {
        let mut exec = mailbox.exec_lock();
        if self.closed.load(Ordering::Acquire)
            || exec.retired()
            || mailbox.is_stopping()
            || exec.queued()
            || exec.owner().is_some()
        {
            return WakeSignal::NONE;
        }
        if !mailbox.mark_enqueued_if_nonempty() {
            return WakeSignal::NONE;
        }
        exec.set_queued(true);
        let last_worker = exec.last_worker();
        let slot_index = mailbox.inner.slot as usize;
        drop(exec);
        let worker = self.select_worker(slot_index, last_worker, true);
        self.push_deferred(worker, mailbox)
    }

    pub(in crate::scheduler) fn finish_enqueue_mailbox(
        &self,
        mailbox: SharedMailbox,
        failed: bool,
    ) -> WakeSignal {
        let mut exec = mailbox.exec_lock();
        assert!(exec.owner().is_none());
        if failed || self.closed.load(Ordering::Acquire) || exec.retired() || mailbox.is_stopping()
        {
            mailbox.set_active_or_queued(false);
            return WakeSignal::NONE;
        }
        if exec.queued() {
            return WakeSignal::NONE;
        }
        if !mailbox.keep_active_if_nonempty() {
            return WakeSignal::NONE;
        }
        exec.set_queued(true);
        let last_worker = exec.last_worker();
        let slot_index = mailbox.inner.slot as usize;
        drop(exec);
        let worker = self.select_worker(slot_index, last_worker, true);
        self.push_deferred(worker, mailbox)
    }

    pub(super) fn try_acquire_mailbox(
        &self,
        worker: usize,
        mailbox: SharedMailbox,
    ) -> Option<run::AcquiredActor> {
        let mut exec = mailbox.exec_lock();
        exec.set_queued(false);
        if exec.retired()
            || mailbox.is_stopping()
            || self.closed.load(Ordering::Acquire)
            || exec.owner().is_some()
        {
            if exec.owner().is_none() {
                mailbox.set_active_or_queued(false);
            }
            return None;
        }
        if mailbox.owner_is_empty() && !mailbox.release_active_if_empty_owner(false) {
            return None;
        }
        exec.set_owner(Some(worker));
        if exec.last_worker() != Some(worker) {
            if exec.last_worker().is_some() {
                exec.record_migration();
            }
            exec.set_last_worker(Some(worker));
        }
        let image = exec
            .take_claimed_image(
                &mailbox.inner.account,
                &mailbox.inner.module,
                mailbox.inner.heap_records,
            )
            .expect("unowned actor image");
        drop(exec);
        self.inc_active(worker);
        Some(run::AcquiredActor { image, mailbox })
    }
}

#[cfg(test)]
mod timer_epoch_tests {
    use super::*;

    #[test]
    fn repeated_later_requests_do_not_trigger_earlier_wakes() {
        let queues = RunQueues::new(2).unwrap();
        let first = Instant::now() + Duration::from_millis(20);
        assert!(queues.publish_earlier_timer(first));
        let stale = queues.timer_epoch();
        assert!(!queues.publish_earlier_timer(first));
        assert!(!queues.publish_earlier_timer(first + Duration::from_millis(1)));
        assert!(!queues.publish_next_timer_checked(stale, None));
        assert!(queues.publish_earlier_timer(first - Duration::from_millis(5)));
    }

    #[test]
    fn publish_next_timer_checked_bumps_epoch_on_earlier_deadline() {
        let queues = RunQueues::new(1).unwrap();
        let stale_epoch = queues.timer_epoch();
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        assert!(queues.publish_next_timer_checked(stale_epoch, Some(deadline)));
        // A concurrent scanner that observed `None` before the earlier deadline
        // was published must see the bumped epoch and refuse to overwrite it.
        assert!(!queues.publish_next_timer_checked(stale_epoch, None));
        assert_ne!(queues.next_timer_ns.load(Ordering::Acquire), u64::MAX);
    }
}
