use super::*;

impl RunQueues {
    pub(in crate::scheduler) fn claim_local(&self, worker: usize) -> Option<run::AcquiredActor> {
        let bit = 1u32 << worker;
        while let Some(mailbox) = self.queues[worker].pop(self, bit) {
            if let Some(acquired) = self.try_acquire_mailbox(worker, mailbox) {
                return Some(acquired);
            }
        }
        None
    }

    /// BEAM/Go-style work-stealing claim: pop from this worker's own run queue
    /// first, then non-blockingly batch-steal from the most congested ready
    /// sibling queue into this worker's local run queue.
    pub(in crate::scheduler) fn claim_or_steal(&self, worker: usize) -> Option<run::AcquiredActor> {
        let _span = crate::profiler::SpanGuard::enter(crate::profiler::SpanKind::WorkerClaim);
        if let Some(acquired) = self.claim_local(worker) {
            return Some(acquired);
        }
        let workers = self.queues.len();
        if workers <= 1 {
            return None;
        }
        let mut remaining_mask =
            self.ready_mask.load(Ordering::Acquire) & !(1u32 << worker) & !WAKE_GLOBAL_BIT;
        if remaining_mask == 0 {
            return None;
        }
        let worker_bit = 1u32 << worker;
        let mut stolen: [Option<SharedMailbox>; MAX_STEAL_BATCH] =
            [const { None }; MAX_STEAL_BATCH];
        while remaining_mask != 0 {
            let victim = if remaining_mask.count_ones() == 1 {
                remaining_mask.trailing_zeros() as usize
            } else {
                let mut scan = remaining_mask;
                let mut best = scan.trailing_zeros() as usize;
                let mut best_len = self
                    .queues
                    .get(best)
                    .map_or(0, WorkerRunQueue::steal_priority);
                scan &= scan - 1;
                while scan != 0 {
                    let candidate = scan.trailing_zeros() as usize;
                    scan &= scan - 1;
                    if let Some(queue) = self.queues.get(candidate) {
                        let len = queue.steal_priority();
                        if len > best_len {
                            best = candidate;
                            best_len = len;
                        }
                    }
                }
                best
            };
            let victim_bit = 1u32 << victim;
            remaining_mask &= !victim_bit;
            if victim >= workers {
                continue;
            }
            loop {
                let count =
                    self.queues[victim].try_steal_batch(&mut stolen, &self.ready_mask, victim_bit);
                if count == 0 {
                    break;
                }
                for idx in 0..count {
                    if let Some(mailbox) = stolen[idx].take()
                        && let Some(acquired) = self.try_acquire_mailbox(worker, mailbox)
                    {
                        if idx + 1 < count {
                            for item in stolen[idx + 1..count].iter().flatten() {
                                item.set_queued_worker(worker);
                            }
                            self.queues[worker].push_batch(
                                &mut stolen[idx + 1..count],
                                &self.ready_mask,
                                worker_bit,
                            );
                        }
                        return Some(acquired);
                    }
                }
            }
        }
        None
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn pop_ready_slot(&self, worker: usize) -> Option<usize> {
        let bit = 1u32 << worker;
        while let Some(mailbox) = self.queues[worker].pop(self, bit) {
            let mut exec = mailbox.exec_lock();
            exec.set_queued(false);
            if exec.retired() {
                continue;
            }
            if exec.owner().is_none() {
                mailbox.set_active_or_queued(false);
            }
            let slot = mailbox.inner.slot as usize;
            drop(exec);
            return Some(slot);
        }
        None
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
            .take_claimed_image_for(&mailbox.inner)
            .expect("unowned actor image");
        drop(exec);
        self.inc_active(worker);
        Some(run::AcquiredActor { image, mailbox })
    }

    pub(in crate::scheduler) fn remove_ready_mailbox(&self, mailbox: &SharedMailbox) {
        let target = Arc::as_ptr(&mailbox.inner);
        let finish = |removed: SharedMailbox| {
            let mut exec = removed.exec_lock();
            exec.set_queued(false);
            if exec.owner().is_none() {
                removed.set_active_or_queued(false);
            }
        };
        let hint = mailbox
            .queued_worker_hint()
            .filter(|&w| w < self.queues.len());
        if let Some(worker) = hint {
            let bit = 1u32 << worker;
            if let Some(removed) = self.queues[worker].remove_mailbox(target, &self.ready_mask, bit)
            {
                finish(removed);
                return;
            }
        }
        for (worker, queue) in self.queues.iter().enumerate() {
            if Some(worker) == hint {
                continue;
            }
            let bit = 1u32 << worker;
            if let Some(removed) = queue.remove_mailbox(target, &self.ready_mask, bit) {
                finish(removed);
                return;
            }
        }
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn remove_ready_slot(&self, slot: usize) {
        for (worker, queue) in self.queues.iter().enumerate() {
            let bit = 1u32 << worker;
            let (removed, requeued) = queue.remove_slot(slot, &self.ready_mask, bit);
            if requeued {
                self.changed.wake_bits(bit);
            }
            if let Some(mailbox) = removed {
                let mut exec = mailbox.exec_lock();
                exec.set_queued(false);
                if exec.owner().is_none() {
                    mailbox.set_active_or_queued(false);
                }
                return;
            }
        }
    }
}

/// Low 16 bits: workers currently parked (max 16 workers).
/// High 16 bits: workers already summoned by a producer and pending unpark.
const PARKED_BITS_MASK: u32 = 0xFFFF;
const SUMMONED_SHIFT: u32 = 16;

pub(in crate::scheduler) struct WorkerWakeHub {
    wake_state: CachePadded<AtomicU32>,
    threads: [OnceLock<Thread>; 16],
    local: OnceLock<std::sync::Weak<ReplyTable>>,
    #[cfg(test)]
    unparks: std::sync::atomic::AtomicU64,
}

impl WorkerWakeHub {
    pub(in crate::scheduler) fn new() -> Self {
        Self {
            wake_state: CachePadded(AtomicU32::new(0)),
            threads: std::array::from_fn(|_| OnceLock::new()),
            local: OnceLock::new(),
            #[cfg(test)]
            unparks: std::sync::atomic::AtomicU64::new(0),
        }
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn unpark_count(&self) -> u64 {
        self.unparks.load(Ordering::Relaxed)
    }

    pub(in crate::scheduler) fn register(&self, worker: usize) {
        if let Some(slot) = self.threads.get(worker) {
            let _ = slot.set(std::thread::current());
        }
    }

    pub(in crate::scheduler) fn register_local(&self, replies: &Arc<ReplyTable>) {
        let _ = self.local.set(Arc::downgrade(replies));
    }

    fn wake(&self, worker: usize) {
        #[cfg(test)]
        self.unparks.fetch_add(1, Ordering::Relaxed);
        if let Some(thread) = self.threads.get(worker).and_then(OnceLock::get) {
            thread.unpark();
        } else if let Some(replies) = self.local.get().and_then(std::sync::Weak::upgrade) {
            replies.notify_reactor_shard(worker);
        }
    }

    #[inline]
    pub(in crate::scheduler) fn parked_mask(&self) -> u32 {
        self.wake_state.load(Ordering::Relaxed) & PARKED_BITS_MASK
    }

    pub(in crate::scheduler) fn mark_parked(&self, bit: u32) {
        let bit = bit & PARKED_BITS_MASK;
        let summoned = bit << SUMMONED_SHIFT;
        let mut cur = self.wake_state.load(Ordering::Relaxed);
        loop {
            let next = (cur | bit) & !summoned;
            match self.wake_state.compare_exchange_weak(
                cur,
                next,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    pub(in crate::scheduler) fn clear_parked(&self, bit: u32) {
        let bit = bit & PARKED_BITS_MASK;
        let clear = bit | (bit << SUMMONED_SHIFT);
        self.wake_state.fetch_and(!clear, Ordering::Release);
    }

    /// Clears a stale summoned bit while remaining parked (e.g. after a
    /// spurious wakeup or idle timeout where no work was observed).
    /// Returns `true` if a summoned bit was actually set and cleared, avoiding
    /// cross-core `SeqCst` RMW invalidations when the worker timed out quietly.
    pub(in crate::scheduler) fn rearm_parked(&self, bit: u32) -> bool {
        let bit = bit & PARKED_BITS_MASK;
        let summoned = bit << SUMMONED_SHIFT;
        if (self.wake_state.load(Ordering::SeqCst) & summoned) == 0 {
            return false;
        }
        (self.wake_state.fetch_and(!summoned, Ordering::SeqCst) & summoned) != 0
    }

    #[inline]
    fn claim_wake_bits(&self, bits: u32, load_ordering: Ordering) -> u32 {
        let state = self.wake_state.load(load_ordering);
        let parked = state & PARKED_BITS_MASK;
        let summoned = (state >> SUMMONED_SHIFT) & PARKED_BITS_MASK;
        let candidates = bits & parked & !summoned;
        if candidates == 0 {
            return 0;
        }
        let prev = self
            .wake_state
            .fetch_or(candidates << SUMMONED_SHIFT, Ordering::AcqRel);
        let prev_summoned = (prev >> SUMMONED_SHIFT) & PARKED_BITS_MASK;
        candidates & !prev_summoned
    }

    #[inline]
    fn claim_wake_one(&self, exclude_bit: u32, load_ordering: Ordering) -> Option<usize> {
        let mut state = self.wake_state.load(load_ordering);
        loop {
            let parked = state & PARKED_BITS_MASK;
            let summoned = (state >> SUMMONED_SHIFT) & PARKED_BITS_MASK;
            let candidates = parked & !summoned & !exclude_bit;
            if candidates == 0 {
                return None;
            }
            let worker = candidates.trailing_zeros() as usize;
            let summon_bit = 1u32 << (worker + SUMMONED_SHIFT as usize);
            match self.wake_state.compare_exchange_weak(
                state,
                state | summon_bit,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(worker),
                Err(actual) => state = actual,
            }
        }
    }

    pub(in crate::scheduler) fn wake_bits(&self, bits: u32) {
        std::sync::atomic::fence(Ordering::SeqCst);
        let mut mask = self.claim_wake_bits(bits, Ordering::Relaxed);
        while mask != 0 {
            let worker = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            self.wake(worker);
        }
    }

    /// Variant of `wake_bits` for callers that already issued a `SeqCst`
    /// atomic publish (e.g. `fast_slot`/`lifo_slot`/`queue_len`): pairs a
    /// `SeqCst` load of `wake_state` with `mark_parked`'s `SeqCst` RMW
    /// without a separate `fence(SeqCst)`.
    #[inline]
    pub(in crate::scheduler) fn wake_bits_seqcst(&self, bits: u32) {
        let mut mask = self.claim_wake_bits(bits, Ordering::SeqCst);
        while mask != 0 {
            let worker = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            self.wake(worker);
        }
    }

    pub(in crate::scheduler) fn wake_one_other(&self, exclude_bit: u32) {
        std::sync::atomic::fence(Ordering::SeqCst);
        self.wake_one_other_fenced(exclude_bit);
    }

    /// Variant of `wake_one_other` for callers that already issued `fence(SeqCst)`.
    #[inline]
    pub(in crate::scheduler) fn wake_one_other_fenced(&self, exclude_bit: u32) {
        if let Some(worker) = self.claim_wake_one(exclude_bit, Ordering::Relaxed) {
            self.wake(worker);
        }
    }

    /// Variant of `wake_one_other` for callers that already issued a `SeqCst`
    /// atomic publish.
    #[inline]
    pub(in crate::scheduler) fn wake_one_other_seqcst(&self, exclude_bit: u32) {
        if let Some(worker) = self.claim_wake_one(exclude_bit, Ordering::SeqCst) {
            self.wake(worker);
        }
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn notify_all(&self) {
        self.wake_bits(u32::MAX);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::scheduler) struct WakeSignal(u32);

impl WakeSignal {
    pub(in crate::scheduler) const NONE: Self = Self(0);
    pub(in crate::scheduler) const ALL: Self = Self(u32::MAX);

    pub(in crate::scheduler) fn worker(index: usize) -> Self {
        Self(1u32 << index)
    }

    pub(in crate::scheduler) fn combine(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub(in crate::scheduler) fn fire(self, hub: &WorkerWakeHub) {
        if self.0 != 0 {
            hub.wake_bits(self.0);
        }
    }
}

impl State {
    pub(in crate::scheduler) fn global_signal_needed(&self) -> bool {
        self.closed || self.requests.has_ready_completions() || self.monitors.has_pending()
    }

    pub(in crate::scheduler) fn maintain_retry_waiting(&self) -> bool {
        self.run_queues.maintain_retry_waiting(self.clock.now())
    }

    pub(in crate::scheduler) fn global_signal_active(&self) -> bool {
        self.closed || (self.global_signal_needed() && !self.maintain_retry_waiting())
    }

    pub(in crate::scheduler) fn wake_all_parked(&self) -> WakeSignal {
        WakeSignal::ALL
    }

    pub(in crate::scheduler) fn should_park(
        &self,
        worker: usize,
        progress: bool,
        attempted: bool,
    ) -> bool {
        !progress
            && (attempted
                || (self.run_queues.is_empty(worker) && !self.run_queues.has_stealable(worker)))
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn reserve_slot(&mut self) -> Result<usize, String> {
        let (index, generation) = self.slot_pool.claim_slot()?;
        self.slots.ensure(index)?;
        let slot = &mut self.slots[index];
        assert!(!slot.creating && slot.actor.is_none() && generation != 0);
        slot.generation = generation;
        slot.creating = true;
        Ok(index)
    }

    pub(in crate::scheduler) fn enqueue(&mut self, pid: SchedulerPid) -> WakeSignal {
        let index = pid.slot as usize;
        let slot = &self.slots[index];
        if self.closed || slot.generation != pid.generation {
            return WakeSignal::NONE;
        }
        let Some(actor) = slot.actor.as_ref() else {
            return WakeSignal::NONE;
        };
        if actor.mailbox.is_stopping() {
            return WakeSignal::NONE;
        }
        self.run_queues.enqueue_mailbox((*actor.mailbox).clone())
    }

    pub(in crate::scheduler) fn finish_enqueue(
        &mut self,
        pid: SchedulerPid,
        failed: bool,
    ) -> WakeSignal {
        let index = pid.slot as usize;
        let slot = &self.slots[index];
        if slot.generation != pid.generation {
            return WakeSignal::NONE;
        }
        let Some(actor) = slot.actor.as_ref() else {
            return WakeSignal::NONE;
        };
        self.run_queues.finish_enqueue_mailbox(
            (*actor.mailbox).clone(),
            failed || self.closed || actor.mailbox.is_stopping(),
        )
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn remove_ready(&mut self, index: usize) {
        self.run_queues.remove_ready_slot(index);
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn pop_ready(&mut self, worker: usize) -> Option<usize> {
        self.run_queues.pop_ready_slot(worker)
    }
}

impl RunQueues {
    pub(in crate::scheduler) fn select_worker(
        &self,
        slot_index: usize,
        last_worker: Option<usize>,
        hysteresis: bool,
    ) -> usize {
        let workers = self.queues.len();
        if workers <= 1 {
            return 0;
        }
        let affinity = last_worker.filter(|&index| index < workers);
        if let Some(previous) = affinity.filter(|_| hysteresis) {
            let queue = &self.queues[previous];
            if queue.len(Ordering::Relaxed) < queue.steal_threshold {
                return previous;
            }
        }
        let parked = self.changed.parked_mask();
        let mask = (1u32 << workers) - 1;
        let awake = mask & !parked;
        let preferred = affinity.unwrap_or_else(|| slot_index % workers);
        let preferred_bit = 1u32 << preferred;
        if hysteresis {
            let compact_cap = 4.min(workers);
            let home = slot_index % compact_cap;
            let spill_threshold = self.queues[home].steal_threshold;
            if self.queues[home].len(Ordering::Relaxed) < spill_threshold {
                return home;
            }
            if awake != 0 {
                let mut best_awake = awake.trailing_zeros() as usize;
                let mut best_qlen = usize::MAX;
                for offset in 0..workers {
                    let candidate = (home + offset) % workers;
                    if (awake & (1u32 << candidate)) == 0 {
                        continue;
                    }
                    let qlen = self.queues[candidate].len(Ordering::Relaxed);
                    if qlen < spill_threshold {
                        return candidate;
                    }
                    if qlen < best_qlen {
                        best_awake = candidate;
                        best_qlen = qlen;
                    }
                }
                if parked == 0 {
                    return best_awake;
                }
            }
            if parked != 0 {
                return parked.trailing_zeros() as usize;
            }
            return home;
        }
        // Latency-sensitive request path (`hysteresis == false`): immediately
        // prefer an awake idle worker (starting with `preferred`).
        if affinity.is_some() && (awake & preferred_bit) != 0 && self.queues[preferred].load() == 0
        {
            return preferred;
        }
        if awake != 0 {
            let mut candidates = awake;
            let mut best_awake = candidates.trailing_zeros() as usize;
            let mut best_awake_load = usize::MAX;
            while candidates != 0 {
                let candidate = candidates.trailing_zeros() as usize;
                let load = self.queues[candidate].load();
                if load == 0 {
                    return candidate;
                }
                if load < best_awake_load {
                    best_awake = candidate;
                    best_awake_load = load;
                }
                candidates &= candidates - 1;
            }
            // Prefer an awake worker's high-priority `request_slot` over waking
            // a parked overflow worker (which pays an OS unpark/park round-trip
            // for a single short request) unless every awake worker already has
            // a queued request or deep backlog.
            if !self.queues[best_awake].is_urgent()
                && best_awake_load < self.queues[best_awake].steal_threshold
            {
                return best_awake;
            }
        }
        if self.queues[preferred].load() == 0 {
            return preferred;
        }
        let mut best = preferred;
        let mut best_load = self.queues[preferred].load();
        for offset in 1..workers {
            let candidate = (preferred + offset) % workers;
            let load = self.queues[candidate].load();
            if load == 0 {
                return candidate;
            }
            if load < best_load {
                best = candidate;
                best_load = load;
            }
        }
        best
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_mailboxes(test: impl FnOnce(&[SharedMailbox; 4])) {
        let limits = Resources {
            bytes: 32 << 20,
            processes: 4,
            messages: 8,
            requests: 4,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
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
        let mailboxes = std::array::from_fn::<_, 4, _>(|_| {
            let pid = handle.spawn(&module, limits).unwrap();
            let state = handle.shared.lock();
            (*state.actor(handle.shared.identity, pid).unwrap().mailbox).clone()
        });
        test(&mailboxes);
        drop((mailboxes, handle, scheduler, module, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn busy_workers_help_once_and_ignore_removed_requests() {
        with_mailboxes(|mailboxes| {
            let queues = RunQueues::new(3).unwrap();
            let slot = |index: usize| mailboxes[index].inner.slot as usize;
            for (worker, mailbox) in mailboxes.iter().take(3).enumerate() {
                queues.push_deferred(worker, mailbox.clone());
            }
            queues.push_request_and_wake(2, mailboxes[3].clone());
            let gate = std::sync::Barrier::new(2);
            let claims = std::thread::scope(|scope| {
                [0, 1]
                    .map(|worker| {
                        let queues = &queues;
                        let gate = &gate;
                        scope.spawn(move || {
                            gate.wait();
                            queues.pop_ready_slot(worker).unwrap()
                        })
                    })
                    .map(|job| job.join().unwrap())
            });
            assert_eq!(
                claims.iter().filter(|&&claimed| claimed == slot(3)).count(),
                1
            );
            let helper = usize::from(claims[1] == slot(3));
            assert_eq!(claims[1 - helper], slot(1 - helper));
            queues.push_request_and_wake(2, mailboxes[3].clone());
            assert_eq!(queues.pop_ready_slot(helper), Some(slot(helper)));
            queues.remove_ready_slot(slot(3));
            queues.push_deferred(helper, mailboxes[helper].clone());
            assert_eq!(queues.pop_ready_slot(helper), Some(slot(helper)));
            assert_eq!(queues.pop_ready_slot(2), Some(slot(2)));
            for worker in 0..3 {
                assert_eq!(queues.pop_ready_slot(worker), None);
            }
        });
    }

    #[test]
    fn slow_slices_let_one_peer_help_a_compact_queue() {
        with_mailboxes(|mailboxes| {
            let queues = RunQueues::new(8).unwrap();
            for mailbox in mailboxes {
                queues.push_deferred(0, mailbox.clone());
            }
            queues.changed.mark_parked(1 << 5);
            queues.observe_slice(0, Duration::from_nanos(500));
            queues.observe_slice(0, Duration::from_micros(10));
            assert!(queues.is_empty(5));
            queues.observe_slice(0, Duration::from_micros(10));
            assert_eq!(queues.local_len(5), 2);
            for (index, worker) in [5, 5, 0, 0].into_iter().enumerate() {
                assert_eq!(
                    queues.pop_ready_slot(worker),
                    Some(mailboxes[index].inner.slot as usize)
                );
            }
            assert!(queues.is_empty(0) && queues.is_empty(5));
        });
    }

    #[test]
    fn ordinary_wakes_retain_stolen_affinity_but_requests_can_move() {
        let queues = RunQueues::new(8).unwrap();
        queues.set_active(7, 1);
        assert_eq!(queues.select_worker(9, None, true), 1);
        assert_eq!(queues.select_worker(9, Some(7), true), 7);
        assert_ne!(queues.select_worker(9, Some(7), false), 7);
        assert_eq!(queues.select_worker(9, Some(8), true), 1);
    }

    #[test]
    fn worker_run_queue_isolates_telemetry_cache_line_and_aggregates_counters() {
        assert!(std::mem::align_of::<WorkerRunQueue>() >= 64);
        let rq = RunQueues::new(4).expect("run queues");
        let base = std::ptr::from_ref(&rq.queues[0].fast_slot) as usize;
        let telemetry = std::ptr::from_ref(&rq.queues[0].completed_messages) as usize;
        assert!(
            telemetry.abs_diff(base) >= 64,
            "telemetry counters must not share a cache line with fast_slot/lock"
        );
        rq.add_completed(0, 10);
        rq.add_completed(2, 25);
        rq.add_completed(99, 100); // out-of-range worker is ignored safely
        rq.inc_failed(1);
        rq.inc_failed(3);
        rq.inc_rejected();
        assert_eq!(rq.total_completed(), 35);
        assert_eq!(rq.total_failed(), 2);
        assert_eq!(rq.total_rejected(), 1);
    }
}
