use super::*;
mod local;
pub use local::LocalWorker;

pub(super) enum Turn {
    Progress,
    Idle { attempted: bool },
    Closed,
}

pub(super) struct Worker {
    shared: Arc<Shared>,
    index: usize,
    preemption: PreemptionToken,
    timer: SharedTimerHandle,
    pool: StackPool,
    pub(super) local: VecDeque<Running>,
    fibers: WorkerFibers,
    sampler: SliceSampler,
    pub(super) hot: bool,
    // A `finish_process` fused continuation carries the already-claimed next
    // message for the same actor; it is dispatched before touching the state
    // lock on the next iteration.
    pending_claim: Option<Claim>,
    // Strict 1:1 interleaving between suspended tasks in `local` and newly
    // ready actors in `run_queues[index]`: after running a `run_queues` claim
    // while `local` is non-empty, `prefer_local` forces the next turn to serve
    // `local.pop_front()` so an unbounded fast-message stream can never starve
    // suspended tasks, while newly woken interactive actors wait at most one
    // slice instead of an entire round of `local.len()` slices.
    prefer_local: bool,
    // Alternates one bounded `HamtReaper` cleanup chunk (<= 32 nodes) between
    // actor turns when deferred teardown work is queued so cleanup progresses
    // even under continuous heartbeat traffic without starving latency-sensitive actors.
    reap_budget: bool,
}

impl Worker {
    pub(super) fn new(
        shared: Arc<Shared>,
        index: usize,
        preemption: PreemptionToken,
        timer: SharedTimerHandle,
        stack_check: fn(usize) -> Result<(), &'static str>,
    ) -> Result<Self, String> {
        stack_check(THREAD_STACK + 65536)?;
        let native_stack_limit = crate::native::stack::current_managed_limit()?;
        let pool = StackPool::new_on_demand(
            &shared.tenant,
            shared.config.capacity.min(MAX_SUSPENDED_PER_WORKER),
            2.min(shared.config.capacity),
        )?;
        let initial_local_cap = shared.config.capacity.min(64);
        let mut local = VecDeque::new();
        local
            .try_reserve_exact(initial_local_cap)
            .map_err(|_| "scheduler active queue allocation failed")?;
        if local.capacity() != initial_local_cap {
            return Err("allocator changed scheduler active queue capacity".into());
        }
        let fibers = WorkerFibers::new(&pool, &preemption, native_stack_limit);
        Ok(Self {
            shared,
            index,
            preemption,
            timer,
            pool,
            local,
            fibers,
            sampler: SliceSampler::default(),
            hot: false,
            pending_claim: None,
            prefer_local: false,
            reap_budget: false,
        })
    }

    pub(super) fn turn(&mut self, batch_limit: usize) -> Turn {
        let shared = &self.shared;
        let index = self.index;
        let pool = &self.pool;
        let local = &mut self.local;
        let fibers = &mut self.fibers;
        let timer = &self.timer;
        let watch = (1u32 << index) | WAKE_GLOBAL_BIT;
        let yield_observed = !shared.observations.is_empty();
        let timer_due = if let Some(now) = shared.run_queues.timer_due_now() {
            shared.drain_due_timers(now);
            true
        } else {
            false
        };
        if self.reap_budget && shared.hamt_reaper.has_pending() {
            self.reap_budget = false;
            if shared
                .hamt_reaper
                .drain_chunk(crate::heap::map::MAP_RELEASE_CHUNK)
                > 0
            {
                self.hot = true;
                return Turn::Progress;
            }
        }
        self.reap_budget = shared.hamt_reaper.has_pending();
        let had_local = !local.is_empty();
        if !had_local {
            self.prefer_local = false;
        } else if self.prefer_local && self.pending_claim.is_none() {
            let mask = shared.run_queues.ready_mask.load(Ordering::Acquire);
            let closed = shared.run_queues.closed.load(Ordering::Acquire);
            if closed || (mask & WAKE_GLOBAL_BIT) != 0 {
                let (wake, should_exit) = {
                    let mut state = shared.worker_lock(index, LockPhase::Claim);
                    let wake = state.maintain(shared.identity);
                    let should_exit = state.closed && local.is_empty();
                    (wake, should_exit)
                };
                wake.fire(&shared.run_queues.changed);
                if should_exit {
                    return Turn::Closed;
                }
            }
            if let Some(active) = local.pop_front() {
                let allow_continue = local.is_empty() && shared.run_queues.local_len(index) == 0;
                let mut run_ctx = WorkerRunCtx {
                    shared,
                    index,
                    pool,
                    timer,
                    fibers,
                    local,
                    sampler: &mut self.sampler,
                };
                if let Some(fused) = run_active_slice(&mut run_ctx, active, allow_continue) {
                    self.pending_claim = Some(fused);
                }
                self.prefer_local = false;
                self.hot = true;
                return Turn::Progress;
            }
        }
        let (mut claim, wake, should_exit) = if let Some(fused) = self.pending_claim.take() {
            (Some(fused), WakeSignal::NONE, false)
        } else {
            let mask = shared.run_queues.ready_mask.load(Ordering::Acquire);
            if !had_local
                && self.hot
                && shared.run_queues.is_empty(index)
                && (mask & WAKE_GLOBAL_BIT) == 0
                && ((mask & !watch) == 0 || !shared.run_queues.has_stealable(index))
                && !shared.has_stealable_suspended()
                && !shared.hamt_reaper.has_pending()
                && !timer_due
            {
                // Nothing is queued for this worker and no global maintenance bit
                // is set. Skip the empty `Claim` lock and go straight into the
                // bounded hot spin; if the spin expires without work, `self.hot` clears
                // and the park path checks timers and shutdown under the lock.
                (None, WakeSignal::NONE, false)
            } else {
                let closed = shared.run_queues.closed.load(Ordering::Acquire);
                let (acquired, wake, should_exit) = if !closed && (mask & WAKE_GLOBAL_BIT) == 0 {
                    // BEAM-style per-worker run-queue claim with work stealing:
                    // pop from this worker's queue or steal from a congested peer
                    // without touching the global mutex.
                    (
                        shared.run_queues.claim_or_steal(index),
                        WakeSignal::NONE,
                        false,
                    )
                } else {
                    let (wake, closed_now, should_exit) = {
                        let mut state = shared.worker_lock(index, LockPhase::Claim);
                        let wake = state.maintain(shared.identity);
                        let closed_now = state.closed;
                        let should_exit =
                            closed_now && local.is_empty() && !shared.has_stealable_suspended();
                        (wake, closed_now, should_exit)
                    };
                    let acquired = if closed_now {
                        None
                    } else {
                        shared.run_queues.claim_or_steal(index)
                    };
                    (acquired, wake, should_exit)
                };
                // Pop from the lock-free mailbox, check direct eligibility, and
                // reserve the direct lease *after* claiming ownership: once
                // `exec.owner() = Some(index)` is published, this worker is the
                // exclusive consumer of `mailbox`.
                let claim = acquired.map(|acquired| {
                    if acquired.mailbox.inner.ready_at_us.load(Ordering::Relaxed) != 0 {
                        let ready_at = acquired
                            .mailbox
                            .inner
                            .ready_at_us
                            .swap(0, Ordering::Relaxed);
                        if ready_at != 0 {
                            let micros = crate::latency::monotonic_us32().wrapping_sub(ready_at);
                            shared
                                .latency
                                .schedule_delay
                                .record_ns(u64::from(micros) * 1000);
                        }
                    }
                    let message = acquired.mailbox.pop_for_claim();
                    Claim {
                        image: acquired.image,
                        message,
                        mailbox: acquired.mailbox,
                    }
                });
                (claim, wake, should_exit)
            }
        };
        wake.fire(&shared.run_queues.changed);
        if should_exit {
            return Turn::Closed;
        }
        let attempted = claim.is_some();
        if let Some(fast_claim) = claim.take_if(|claim| claim.message.fast_eligible()) {
            let max_batch = if had_local { 1 } else { batch_limit };
            let mut run_ctx = WorkerRunCtx {
                shared,
                index,
                pool,
                timer,
                fibers,
                local,
                sampler: &mut self.sampler,
            };
            let (progressed, continued) =
                run_fast_claim(&mut run_ctx, fast_claim, yield_observed, max_batch);
            self.pending_claim = continued;
            if had_local {
                self.prefer_local = true;
                self.hot = true;
                return Turn::Progress;
            }
            if !local.is_empty() {
                self.prefer_local = false;
                self.hot = true;
                return Turn::Progress;
            }
            if progressed {
                self.hot = true;
                return Turn::Progress;
            }
        } else {
            let next_active = match claim {
                Some(claim) => {
                    let started = start(shared, index, claim, pool, &self.preemption, fibers);
                    if had_local {
                        if let Some(started) = started {
                            assert!(local.len() < shared.config.capacity);
                            local.push_back(started);
                        }
                        self.prefer_local = true;
                        self.hot = true;
                        return Turn::Progress;
                    }
                    started
                }
                None => {
                    self.prefer_local = false;
                    local.pop_front().or_else(|| {
                        let stolen = shared.try_steal_suspended(index)?;
                        {
                            let mut exec = stolen.mailbox.exec_lock();
                            if exec.owner() != Some(index) {
                                if exec.owner().is_some() {
                                    exec.record_migration();
                                }
                                exec.set_owner(Some(index));
                                exec.set_last_worker(Some(index));
                            }
                        }
                        Some(stolen)
                    })
                }
            };
            if let Some(active) = next_active {
                let allow_continue = self.pending_claim.is_none()
                    && local.is_empty()
                    && shared.run_queues.local_len(index) == 0;
                let mut run_ctx = WorkerRunCtx {
                    shared,
                    index,
                    pool,
                    timer,
                    fibers,
                    local,
                    sampler: &mut self.sampler,
                };
                if let Some(fused) = run_active_slice(&mut run_ctx, active, allow_continue) {
                    self.pending_claim = Some(fused);
                }
                self.prefer_local = false;
                self.hot = true;
                return Turn::Progress;
            }
        }
        if shared
            .hamt_reaper
            .drain_chunk(crate::heap::map::MAP_RELEASE_CHUNK)
            > 0
        {
            self.reap_budget = false;
            self.hot = true;
            return Turn::Progress;
        }
        Turn::Idle { attempted }
    }

    pub(super) fn reclaim_idle_memory(&self) {
        self.shared.drain_warm_mailboxes(self.index);
        self.pool.reclaim_idle_pages();
    }
}
