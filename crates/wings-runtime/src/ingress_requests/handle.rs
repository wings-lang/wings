use super::*;

impl ReplySlot {
    /// If `observed` shows this generation's publisher has claimed the fast
    /// scalar path (`PHASE_SCALAR_WRITING` or `PHASE_SCALAR_READY`), spin over
    /// the bounded `scalar_value` store until `PHASE_SCALAR_READY` is visible.
    #[inline]
    fn wait_scalar_ready_if_writing(&self, generation: u32, observed: u64) -> bool {
        let (obs_gen, phase) = unpack_generation_phase(observed);
        if obs_gen != generation {
            return false;
        }
        if phase == PHASE_SCALAR_READY {
            return true;
        }
        if phase != PHASE_SCALAR_WRITING {
            return false;
        }
        let mut backoff = crate::scheduler::locks::Backoff::new();
        loop {
            backoff.snooze();
            let (cur_gen, cur_phase) =
                unpack_generation_phase(self.gen_phase.load(Ordering::Acquire));
            debug_assert_eq!(cur_gen, generation);
            if cur_phase == PHASE_SCALAR_READY {
                return true;
            }
        }
    }
}

impl ReplyTable {
    #[inline]
    pub(crate) fn attach_deferred(
        &self,
        index: u16,
        generation: u32,
        token: crate::scheduler::DeferredCancel,
    ) -> bool {
        let mut slot = self.slots[usize::from(index)].lock();
        if slot.generation != generation {
            return false;
        }
        let Some(pending) = slot
            .pending
            .as_mut()
            .filter(|pending| pending.caller && pending.publisher && pending.outcome.is_none())
        else {
            return false;
        };
        pending.deferred = Some(token);
        true
    }
}

impl IngressRequest {
    pub fn reply_type(&self) -> ValueType {
        self.reply_type
    }

    #[inline]
    pub fn slot(&self) -> u16 {
        self.slot as u16
    }

    #[inline]
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

    #[inline]
    fn retire_scalar_ready(&mut self) -> i64 {
        let slot_ref = &self.table.slots[self.slot];
        let value = slot_ref.scalar_value.load(Ordering::Relaxed);
        // The publisher already transitioned `PHASE_PENDING -> PHASE_SCALAR_READY`
        // and never touches `slot_ref` state again, but lagging notifications
        // can still lock it — so the state write is lock-guarded like every
        // other access. The generation bump publishes atomically in the packed
        // word so publisher compare-exchanges stop matching immediately.
        let (retired, reusable) = {
            let mut slot = slot_ref.lock();
            let charge = slot.pending.take().map(|pending| {
                self.reply_type = pending.resolved_type(self.reply_type);
                pending.charge
            });
            slot.generation = slot.generation.checked_add(1).unwrap_or(0);
            slot_ref.gen_phase.store(
                pack_generation_phase(slot.generation, PHASE_SLOW_READY),
                Ordering::Release,
            );
            (charge, slot.generation != 0)
        };
        if reusable {
            self.table.release_free_slot(self.slot);
        }
        drop(retired);
        value
    }

    pub fn try_take(&mut self) -> Result<Option<RequestOutcome>, crate::RuntimeError> {
        self.take(&mut None)
    }

    /// Polls with a caller-reused clock. A reactor checking many requests can
    /// pass the same `now` cache across a collection cycle; the clock is read
    /// lazily only when a request is not already complete.
    pub fn try_take_cached(
        &mut self,
        now: &mut Option<Instant>,
    ) -> Result<Option<RequestOutcome>, crate::RuntimeError> {
        self.take(now)
    }

    fn take(
        &mut self,
        now: &mut Option<Instant>,
    ) -> Result<Option<RequestOutcome>, crate::RuntimeError> {
        if !self.active {
            return Err(crate::RuntimeError::RequestAlreadyConsumed);
        }
        let slot_ref = &self.table.slots[self.slot];
        let packed = slot_ref.gen_phase.load(Ordering::Acquire);
        if slot_ref.wait_scalar_ready_if_writing(self.generation, packed) {
            self.table
                .trace_request(self, crate::request_trace::PHASE_OBSERVED, None, 0);
            self.active = false;
            return Ok(Some(RequestOutcome::Reply(self.retire_scalar_ready())));
        }
        let (_, phase) = unpack_generation_phase(packed);
        if phase != PHASE_SLOW_READY {
            let current = *now.get_or_insert_with(Instant::now);
            if current < self.deadline {
                return Ok(None);
            }
            if phase == PHASE_PENDING
                && slot_ref
                    .gen_phase
                    .compare_exchange(
                        pack_generation_phase(self.generation, PHASE_PENDING),
                        pack_generation_phase(self.generation, PHASE_SLOW_PENDING),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .err()
                    .is_some_and(|actual| {
                        slot_ref.wait_scalar_ready_if_writing(self.generation, actual)
                    })
            {
                self.table
                    .trace_request(self, crate::request_trace::PHASE_OBSERVED, None, 0);
                self.active = false;
                return Ok(Some(RequestOutcome::Reply(self.retire_scalar_ready())));
            }
        }
        let mut slot = slot_ref.lock();
        let Some(pending) = slot.pending.as_mut() else {
            return Err(crate::RuntimeError::RequestAlreadyConsumed);
        };
        if pending.outcome.is_none() && *now.get_or_insert_with(Instant::now) >= pending.deadline {
            pending.cancel_deferred();
            pending.outcome = Some(RequestOutcome::TimedOut);
        }
        let outcome = if !pending.publisher {
            pending.outcome.take()
        } else {
            pending.outcome.clone()
        };
        if outcome.is_some() {
            self.reply_type = pending.resolved_type(self.reply_type);
            // Record before `retire` advances the generation and releases the
            // slot; otherwise a reused slot can drop the observation event.
            self.table
                .trace_request(self, crate::request_trace::PHASE_OBSERVED, None, 0);
            pending.caller = false;
            self.active = false;
        }
        let (retired, reusable) = retire(slot_ref, &mut slot);
        drop(slot);
        if reusable {
            self.table.release_free_slot(self.slot);
        }
        drop(retired);
        Ok(outcome)
    }

    /// Non-blocking check against a caller-captured clock: a reactor polling
    /// many in-flight requests reads the clock once per cycle instead of once
    /// per slot. Mirrors `wait(Duration::ZERO)`; readiness is authoritative,
    /// and `now` only decides whether the deadline branch is entered.
    pub fn poll(&mut self, now: Instant) -> Result<Option<RequestOutcome>, crate::RuntimeError> {
        if !self.active {
            return Err(crate::RuntimeError::RequestAlreadyConsumed);
        }
        if self.table.slots[self.slot].is_ready(Ordering::Acquire) || now >= self.deadline {
            return self.try_take();
        }
        Ok(None)
    }

    pub fn wait(
        &mut self,
        max_wait: Duration,
    ) -> Result<Option<RequestOutcome>, crate::RuntimeError> {
        // Guard against pathological overflow (e.g. `Duration::MAX`) while
        // deferring the `Instant::now()` clock read until we actually miss the
        // fast ready/spin paths.
        const MAX_SAFE_WAIT: Duration = Duration::from_secs(3600 * 24 * 365 * 100);
        let mut cached_end = if max_wait > MAX_SAFE_WAIT {
            Some(
                Instant::now()
                    .checked_add(max_wait)
                    .ok_or(crate::RuntimeError::RequestDeadlineOverflow)?,
            )
        } else {
            None
        };
        if !self.active {
            return Err(crate::RuntimeError::RequestAlreadyConsumed);
        }
        let slot_ref = &self.table.slots[self.slot];
        if slot_ref.is_ready(Ordering::Acquire) {
            return self.try_take();
        }
        if max_wait.is_zero() {
            return self.poll(Instant::now());
        }
        let mut backoff = crate::scheduler::locks::Backoff::new();
        for _ in 0..16 {
            backoff.spin();
            if slot_ref.is_ready(Ordering::Acquire) {
                return self.try_take();
            }
        }
        let end = match cached_end.take() {
            Some(end) => end,
            None => Instant::now()
                .checked_add(max_wait)
                .ok_or(crate::RuntimeError::RequestDeadlineOverflow)?,
        };
        if slot_ref.is_ready(Ordering::Acquire) {
            return self.try_take();
        }
        let current = std::thread::current();
        struct WaiterGuard<'slot>(&'slot ReplySlot);
        impl Drop for WaiterGuard<'_> {
            fn drop(&mut self) {
                if self.0.has_waiter.load(Ordering::Relaxed) {
                    let mut slot = self.0.lock();
                    slot.waiter = None;
                    self.0.has_waiter.store(false, Ordering::Release);
                }
            }
        }
        let _guard = WaiterGuard(slot_ref);
        loop {
            if !slot_ref.has_waiter.load(Ordering::Acquire) {
                let mut slot = slot_ref.lock();
                slot.waiter = Some(current.clone());
                slot_ref.has_waiter.store(true, Ordering::SeqCst);
            }
            let ready = slot_ref.is_ready(Ordering::SeqCst);
            let now = Instant::now();
            if ready || now >= self.deadline {
                drop(_guard);
                return self.try_take();
            }
            if now >= end {
                return Ok(None);
            }
            let duration = end.min(self.deadline).saturating_duration_since(now);
            std::thread::park_timeout(duration);
            if slot_ref.is_ready(Ordering::Acquire) {
                drop(_guard);
                return self.try_take();
            }
        }
    }

    /// Marks the request `Cancelled` (or `TimedOut` past its deadline) and
    /// wakes any waiter. This does not release the request: its quota charge
    /// and reply slot stay held until the caller consumes the outcome with
    /// `try_take` or drops the handle. Callers holding many cancelled
    /// requests should take or drop them promptly.
    pub fn cancel(&self) -> Result<(), crate::RuntimeError> {
        if !self.active {
            return Err(crate::RuntimeError::RequestAlreadyConsumed);
        }
        let slot_ref = &self.table.slots[self.slot];
        if slot_ref
            .gen_phase
            .compare_exchange(
                pack_generation_phase(self.generation, PHASE_PENDING),
                pack_generation_phase(self.generation, PHASE_SLOW_PENDING),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .err()
            .is_some_and(|actual| slot_ref.wait_scalar_ready_if_writing(self.generation, actual))
        {
            self.table.notify_slot(self.slot);
            return Ok(());
        }
        let mut slot = slot_ref.lock();
        let Some(pending) = slot.pending.as_mut() else {
            return Err(crate::RuntimeError::RequestAlreadyConsumed);
        };
        if pending.outcome.is_none() {
            pending.cancel_deferred();
            pending.outcome = Some(if Instant::now() >= pending.deadline {
                RequestOutcome::TimedOut
            } else {
                RequestOutcome::Cancelled
            });
        }
        slot_ref.gen_phase.store(
            pack_generation_phase(self.generation, PHASE_SLOW_READY),
            Ordering::SeqCst,
        );
        let thread = slot.waiter.take();
        slot_ref.has_waiter.store(false, Ordering::Release);
        drop(slot);
        if let Some(thread) = thread {
            thread.unpark();
        }
        self.table.notify_reactor_wake(self.slot);
        Ok(())
    }
}

impl Drop for IngressRequest {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let slot_ref = &self.table.slots[self.slot];
        if slot_ref
            .gen_phase
            .compare_exchange(
                pack_generation_phase(self.generation, PHASE_PENDING),
                pack_generation_phase(self.generation, PHASE_SLOW_PENDING),
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .err()
            .is_some_and(|actual| slot_ref.wait_scalar_ready_if_writing(self.generation, actual))
        {
            let _ = self.retire_scalar_ready();
            return;
        }
        let mut slot = slot_ref.lock();
        if slot.generation != self.generation {
            return;
        }
        if let Some(pending) = &mut slot.pending {
            pending.caller = false;
            if pending.outcome.is_none() {
                pending.cancel_deferred();
                pending.outcome = Some(RequestOutcome::Cancelled);
            }
        }
        let (retired, reusable) = retire(slot_ref, &mut slot);
        drop(slot);
        if reusable {
            self.table.release_free_slot(self.slot);
        }
        drop(retired);
    }
}

impl ReplyPublisher<'_> {
    #[inline]
    pub(crate) fn into_parts(self) -> (u16, u32) {
        let me = std::mem::ManuallyDrop::new(self);
        (me.slot, me.generation)
    }

    #[cfg(test)]
    pub(crate) fn complete(self, value: i64) {
        let me = std::mem::ManuallyDrop::new(self);
        me.table
            .finish_scalar(me.slot as usize, me.generation, value);
    }
}

impl Drop for ReplyPublisher<'_> {
    fn drop(&mut self) {
        self.table
            .finish(self.slot as usize, self.generation, RequestOutcome::Failed);
    }
}

impl Pending {
    fn cancel_deferred(&mut self) {
        if let Some(token) = self.deferred.take() {
            token.cancel();
            self.publisher = false;
        }
    }
}
