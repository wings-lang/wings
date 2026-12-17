use super::*;

impl SharedMailbox {
    /// Reserves the next logical position and returns its owning `(chunk, pos)`
    /// or `None` when chunk admission fails. The mailbox has no capacity of its
    /// own: how many messages may be outstanding is the owner account's
    /// `messages` quota, charged when the envelope was built.
    fn reserve_position(&self) -> Option<(*mut Chunk, usize)> {
        let observation = self
            .inner
            .shared
            .contention_observation
            .as_deref()
            .map(|observation| &observation.mailbox);
        let mut raw_tail = self.inner.tail.load(Ordering::Acquire);
        let mut failures = 0u64;
        let mut yields = 0u64;
        let mut backoff = locks::Backoff::new();
        let mut contended_at = None;
        let result = loop {
            if (raw_tail & TAIL_LOCK_BIT) != 0 {
                failures = failures.saturating_add(1);
                if observation.is_some() {
                    contended_at.get_or_insert_with(Instant::now);
                }
                if backoff.snooze() {
                    yields = yields.saturating_add(1);
                }
                raw_tail = self.inner.tail.load(Ordering::Acquire);
                continue;
            }
            let pos = raw_tail & TAIL_POSITION;
            let actual = if (pos & MAILBOX_CHUNK_MASK) == 0 || raw_tail & TAIL_COLD_BIT != 0 {
                match self.inner.tail.compare_exchange_weak(
                    raw_tail,
                    pos | TAIL_LOCK_BIT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let new_chunk = self.inner.acquire_chunk(pos & !MAILBOX_CHUNK_MASK);
                        if new_chunk.is_null() {
                            self.inner.tail.store(raw_tail, Ordering::Release);
                            break None;
                        }
                        let prev = self.inner.tail_chunk.load(Ordering::Acquire);
                        self.inner.tail_chunk.store(new_chunk, Ordering::Release);
                        if prev.is_null() {
                            self.inner.first_chunk.store(new_chunk, Ordering::Release);
                        } else {
                            // Safety: `prev.next` is still null, so the
                            // consumer cannot advance past or free `prev` until
                            // this store becomes visible.
                            unsafe {
                                (*prev).next.store(new_chunk, Ordering::Release);
                            }
                        }
                        self.inner.tail.store(pos + 1, Ordering::Release);
                        break Some((new_chunk, pos));
                    }
                    Err(actual) => actual,
                }
            } else {
                // Non-boundary fast path: load `tail_chunk` after `tail` so if a
                // concurrent boundary install advanced `tail_chunk`, the CAS on
                // `tail` below is guaranteed to fail and we never dereference it.
                let chunk = self.inner.tail_chunk.load(Ordering::Acquire);
                match self.inner.tail.compare_exchange_weak(
                    pos,
                    pos + 1,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        debug_assert!(!chunk.is_null());
                        debug_assert_eq!(unsafe { (*chunk).base }, pos & !MAILBOX_CHUNK_MASK);
                        break Some((chunk, pos));
                    }
                    Err(actual) => actual,
                }
            };
            failures = failures.saturating_add(1);
            if observation.is_some() {
                contended_at.get_or_insert_with(Instant::now);
            }
            // A long backoff can outlast several reservations. Retry from a fresh tail.
            raw_tail = if backoff.spin_requires_refresh() {
                self.inner.tail.load(Ordering::Acquire)
            } else {
                actual
            };
        };
        if let Some((observation, contended_at)) = observation.zip(contended_at) {
            observation.record_contended(failures, yields, contended_at.elapsed());
        }
        result
    }

    /// Publishes an envelope into a previously reserved chunk slot.
    ///
    /// # Safety
    /// `(chunk, pos)` must come from a successful `reserve_position` on this
    /// mailbox; `chunk` remains alive until the consumer reads `ready[off] == 1`.
    unsafe fn publish_position(&self, chunk: *mut Chunk, pos: usize, message: Envelope) {
        let off = pos & MAILBOX_CHUNK_MASK;
        unsafe {
            let slot = &(*chunk).slots[off];
            (*slot.data.get()).write(message);
            slot.ready.store(1, Ordering::Release);
        }
        self.inner.shared.gauge.add(1);
    }

    pub(in crate::scheduler) fn try_push_fast(
        &self,
        closed: &AtomicBool,
        message: Envelope,
    ) -> Result<bool, FastPushError> {
        self.try_push_fast_returning(closed, message)
            .map_err(|(err, message)| {
                message.discard(&self.inner.account, &self.inner.shared.replies);
                err
            })
    }

    pub(in crate::scheduler) fn try_push_fast_returning(
        &self,
        closed: &AtomicBool,
        message: Envelope,
    ) -> Result<bool, (FastPushError, Envelope)> {
        if closed.load(Ordering::Acquire)
            || self.inner.stopping.load(Ordering::Acquire)
            || self.is_retired()
        {
            return Err((FastPushError::ClosedOrStopped, message));
        }
        let Some((chunk, pos)) = self.reserve_position() else {
            return Err((FastPushError::ResourceExhausted, message));
        };
        unsafe {
            self.publish_position(chunk, pos, message);
        }
        // Pair with `release_active_if_empty_owner`'s `SeqCst` store/load so a
        // push cannot observe `active_or_queued == true` while the finishing
        // owner observes the old `tail` and strands this envelope.
        std::sync::atomic::fence(Ordering::SeqCst);
        // Under sustained load the flag stays set; a plain load avoids an
        // RMW on this contended line for every hot push. The swap below still
        // publishes for the (rare) clear-and-set transition.
        if self.inner.active_or_queued.load(Ordering::Relaxed) {
            return Ok(true);
        }
        let was_active = self.inner.active_or_queued.swap(true, Ordering::AcqRel);
        if !was_active && pos & (crate::latency::SCHEDULE_SAMPLE_EVERY - 1) == 0 {
            self.inner
                .ready_at_us
                .store(crate::latency::monotonic_us32(), Ordering::Relaxed);
        }
        Ok(was_active)
    }

    pub(in crate::scheduler) fn push(&self, message: Envelope) -> Result<(), String> {
        match self.push_admitted(message) {
            None => Ok(()),
            Some(rejected) => {
                rejected.discard(&self.inner.account, &self.inner.shared.replies);
                Err(crate::VmError::ResourceExhausted(self.inner.account.level()).into())
            }
        }
    }

    pub(in crate::scheduler) fn push_checked(
        &self,
        message: Envelope,
    ) -> Result<(), crate::VmError> {
        match self.push_admitted(message) {
            None => Ok(()),
            Some(rejected) => {
                rejected.discard(&self.inner.account, &self.inner.shared.replies);
                Err(crate::VmError::ResourceExhausted(
                    self.inner.account.level(),
                ))
            }
        }
    }

    /// Enqueues one envelope; returns it back when the mailbox cannot take
    /// another ring chunk within its byte quota.
    pub(in crate::scheduler) fn push_admitted(&self, message: Envelope) -> Option<Envelope> {
        let Some((chunk, pos)) = self.reserve_position() else {
            return Some(message);
        };
        unsafe {
            self.publish_position(chunk, pos, message);
        }
        None
    }

    /// Owner-only: resolves the chunk containing `pos`, advancing `head_chunk`
    /// and recycling/freeing every fully-consumed chunk crossed along the way.
    ///
    /// # Safety
    /// Caller must have exclusive consumer ownership and know `pos < tail`.
    pub(super) unsafe fn ensure_head_chunk(&self, pos: usize) -> *mut Chunk {
        let mut chunk = unsafe { *self.inner.head_chunk.get() };
        if chunk.is_null() {
            let mut backoff = locks::Backoff::new();
            loop {
                chunk = self.inner.first_chunk.load(Ordering::Acquire);
                if !chunk.is_null() {
                    break;
                }
                backoff.snooze();
            }
            unsafe { *self.inner.head_chunk.get() = chunk };
        }
        while pos >= unsafe { (*chunk).base } + MAILBOX_CHUNK_SIZE {
            let mut backoff = locks::Backoff::new();
            let next = loop {
                let ptr = unsafe { (*chunk).next.load(Ordering::Acquire) };
                if !ptr.is_null() {
                    break ptr;
                }
                backoff.snooze();
            };
            unsafe { *self.inner.head_chunk.get() = next };
            self.inner.recycle_or_free_chunk(chunk);
            chunk = next;
        }
        chunk
    }

    /// Owner-only non-blocking variant of `ensure_head_chunk`.
    unsafe fn try_head_chunk(&self, pos: usize) -> Option<*mut Chunk> {
        let mut chunk = unsafe { *self.inner.head_chunk.get() };
        if chunk.is_null() {
            chunk = self.inner.first_chunk.load(Ordering::Acquire);
            if chunk.is_null() {
                return None;
            }
            unsafe { *self.inner.head_chunk.get() = chunk };
        }
        while pos >= unsafe { (*chunk).base } + MAILBOX_CHUNK_SIZE {
            let next = unsafe { (*chunk).next.load(Ordering::Acquire) };
            if next.is_null() {
                return None;
            }
            unsafe { *self.inner.head_chunk.get() = next };
            self.inner.recycle_or_free_chunk(chunk);
            chunk = next;
        }
        Some(chunk)
    }

    /// Owner-only: returns the next envelope. Restored and prefetched
    /// (stashed) messages come out first in original queue order; a producer
    /// that reserved but has not published yet is waited on briefly: the
    /// claim path only runs here once a completed push made the actor ready,
    /// so the wait is bounded by the publishing store itself. Ring pops
    /// opportunistically move a short run into the private stash so the next
    /// claims touch no shared line at all.
    pub(in crate::scheduler) fn pop_for_claim(&self) -> Envelope {
        let stashed = unsafe {
            (*self.inner.stash.get())
                .as_deref_mut()
                .and_then(VecDeque::pop_front)
        };
        let message = match stashed {
            Some(message) => message,
            None => {
                let pos = unsafe { *self.inner.head.get() };
                let chunk = unsafe { self.ensure_head_chunk(pos) };
                let off = pos & MAILBOX_CHUNK_MASK;
                let slot = unsafe { &(*chunk).slots[off] };
                let mut backoff = locks::Backoff::new();
                while slot.ready.load(Ordering::Acquire) == 0 {
                    backoff.snooze();
                }
                let message = unsafe { (*slot.data.get()).assume_init_read() };
                self.prefetch(pos + 1);
                message
            }
        };
        message.reply.trace(
            &self.inner.shared.replies,
            crate::request_trace::PHASE_ENVELOPE_POP,
            None,
            0,
        );
        self.bump_popped(1);
        message
    }

    /// Owner-only: the single writer of `popped`.
    #[inline]
    fn bump_popped(&self, by: usize) {
        let popped = self.inner.popped.load(Ordering::Relaxed);
        self.inner.popped.store(popped + by, Ordering::Release);
        self.inner.shared.gauge.add(-(by as i64));
    }

    /// Owner-only: moves up to `prefetch_limit - 1` published envelopes starting at
    /// logical position `head` from the ring into the private stash. This is
    /// owner-private bookkeeping: observers see only `tail` and `popped`, and
    /// the moved messages are still unpopped, so nothing is published here.
    fn prefetch(&self, head: usize) {
        let limit = usize::from(self.inner.prefetch_limit);
        unsafe { *self.inner.head.get() = head };
        let tail = self.inner.tail_pos();
        if limit <= 1 || head >= tail {
            return;
        }
        let mut moved = 0usize;
        let stash_slot = unsafe { &mut *self.inner.stash.get() };
        let stash = match stash_slot.as_deref_mut() {
            Some(stash) => stash,
            None => {
                let mut fresh = VecDeque::new();
                if fresh.try_reserve_exact(limit).is_err() {
                    return;
                }
                stash_slot.insert(Box::new(fresh))
            }
        };
        for pos in head..head.saturating_add(limit - 1).min(tail) {
            let Some(chunk) = (unsafe { self.try_head_chunk(pos) }) else {
                break;
            };
            let off = pos & MAILBOX_CHUNK_MASK;
            let slot = unsafe { &(*chunk).slots[off] };
            if slot.ready.load(Ordering::Acquire) == 0 {
                break;
            }
            let message = unsafe { (*slot.data.get()).assume_init_read() };
            stash.push_back(message);
            moved += 1;
        }
        let new_head = head + moved;
        // If we stopped right on a chunk boundary and the successor chunk is
        // already linked, recycle the finished chunk eagerly so burst memory
        // drops as soon as the consumer drains each chunk.
        let _ = unsafe { self.try_head_chunk(new_head) };
        unsafe {
            *self.inner.head.get() = new_head;
        }
    }

    #[cfg(test)]
    /// Test-only pop that also refunds the envelope charge, mirroring the
    /// accounting the claim + completion path performs.
    pub(in crate::scheduler) fn pop(&self) -> Envelope {
        let mut message = self.pop_for_claim();
        message.refund(&self.inner.account);
        message.reply.abandon_external(&self.inner.shared.replies);
        message
    }

    /// Owner-only: metadata for the front envelope (stash first), or `None`
    /// when nothing is published at the head.
    fn front_message(&self) -> Option<&Envelope> {
        if let Some(stashed) = unsafe {
            (*self.inner.stash.get())
                .as_deref()
                .and_then(VecDeque::front)
        } {
            return Some(stashed);
        }
        let pos = unsafe { *self.inner.head.get() };
        let chunk = unsafe { self.try_head_chunk(pos) }?;
        let off = pos & MAILBOX_CHUNK_MASK;
        let slot = unsafe { &(*chunk).slots[off] };
        if slot.ready.load(Ordering::Acquire) == 0 {
            return None;
        }
        Some(unsafe { (*slot.data.get()).assume_init_ref() })
    }

    pub(in crate::scheduler) fn front_is_fast(&self) -> bool {
        self.front_message().is_some_and(Envelope::fast_eligible)
    }

    /// Owner-only batch pop: pops the next fast-eligible envelope when at least
    /// `threshold` messages are queued and the actor is not stopping.
    pub(in crate::scheduler) fn try_pop_batch_fast(&self, threshold: usize) -> Option<Envelope> {
        if self.inner.stopping.load(Ordering::Relaxed) || self.queued() < threshold {
            return None;
        }
        if !self.front_message()?.fast_eligible() {
            return None;
        }
        Some(self.pop_for_claim())
    }

    #[cfg(test)]
    pub(crate) fn stash_capacity(&self) -> usize {
        unsafe {
            (*self.inner.stash.get())
                .as_deref()
                .map_or(0, VecDeque::capacity)
        }
    }

    /// Owner-only: return the last claim before releasing the consumer.
    pub(in crate::scheduler) fn restore(&self, message: Envelope) {
        let stash_slot = unsafe { &mut *self.inner.stash.get() };
        if let Some(stash) = stash_slot.as_deref_mut() {
            debug_assert!(stash.len() < stash.capacity());
            stash.push_front(message);
        } else {
            // Without a stash prefetch never crosses the claimed slot. Only
            // the consumer touches its data after the producer marked it ready.
            unsafe {
                let head = &mut *self.inner.head.get();
                *head -= 1;
                let chunk = *self.inner.head_chunk.get();
                debug_assert_eq!((*chunk).base, *head & !MAILBOX_CHUNK_MASK);
                (*(*chunk).slots[*head & MAILBOX_CHUNK_MASK].data.get()).write(message);
            }
        }
        let popped = self.inner.popped.load(Ordering::Relaxed);
        debug_assert!(popped > 0);
        self.inner.popped.store(popped - 1, Ordering::Release);
        self.inner.shared.gauge.add(1);
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn with_slot0_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let chunk = self.inner.first_chunk.load(Ordering::Acquire);
        assert!(!chunk.is_null(), "first mailbox chunk allocated");
        f(
            &unsafe { (*(*chunk).slots[0].data.get()).assume_init_ref() }
                .bytes()
                .data,
        )
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn allocated_chunks(&self) -> usize {
        self.inner.chunk_tokens.load(Ordering::Acquire)
    }
}
