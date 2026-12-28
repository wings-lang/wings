use super::*;

pub(in crate::scheduler) struct MailboxInit {
    pub image: Option<DetachedProcess>,
    pub template_state: Option<i64>,
    pub committed_state: Option<i64>,
    pub prefetch_limit: usize,
    pub heap_records: Option<std::num::NonZeroU16>,
    pub actor_charge_bytes: u32,
}

fn prefix_len(position: usize, requested: usize) -> usize {
    requested.min(MAILBOX_CHUNK_SIZE - (position & MAILBOX_CHUNK_MASK))
}

impl SharedMailbox {
    /// Reserves a prefix up to the chunk boundary and returns its first `(chunk, pos)`
    /// or `None` when chunk admission fails. The mailbox has no capacity of its
    /// own: how many messages may be outstanding is the owner account's
    /// `messages` quota, charged when the envelope was built.
    fn reserve_positions<const BATCH: bool>(
        &self,
        requested: usize,
    ) -> Option<(*mut Chunk, usize)> {
        let observation = self
            .inner
            .shared
            .contention_observation
            .as_deref()
            .map(|observation| &observation.mailbox);
        let queue = self.inner.activate()?;
        let mut raw_tail = queue.tail.load(Ordering::Acquire);
        let mut failures = 0u64;
        let mut yields = 0u64;
        let mut install = locks::Backoff::new();
        let mut retry = locks::Backoff::new();
        let mut contended_at = None;
        let result = loop {
            if (raw_tail & TAIL_LOCK_BIT) != 0 {
                failures = failures.saturating_add(1);
                if observation.is_some() {
                    contended_at.get_or_insert_with(Instant::now);
                }
                if install.snooze() {
                    yields = yields.saturating_add(1);
                }
                raw_tail = queue.tail.load(Ordering::Acquire);
                continue;
            }
            let pos = raw_tail & TAIL_POSITION;
            let count = if BATCH { prefix_len(pos, requested) } else { 1 };
            let actual = if (pos & MAILBOX_CHUNK_MASK) == 0 || raw_tail & TAIL_COLD_BIT != 0 {
                match queue.tail.compare_exchange_weak(
                    raw_tail,
                    pos | TAIL_LOCK_BIT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        let new_chunk = self.inner.acquire_chunk(pos & !MAILBOX_CHUNK_MASK);
                        if new_chunk.is_null() {
                            queue.tail.store(raw_tail, Ordering::Release);
                            break None;
                        }
                        let prev = queue.tail_chunk.load(Ordering::Acquire);
                        queue.tail_chunk.store(new_chunk, Ordering::Release);
                        if prev.is_null() {
                            queue.first_chunk.store(new_chunk, Ordering::Release);
                        } else {
                            // Safety: `prev.next` is still null, so the
                            // consumer cannot advance past or free `prev` until
                            // this store becomes visible.
                            unsafe {
                                (*prev).next.store(new_chunk, Ordering::Release);
                            }
                        }
                        queue.tail.store(pos + count, Ordering::SeqCst);
                        break Some((new_chunk, pos));
                    }
                    Err(actual) => actual,
                }
            } else {
                // Non-boundary fast path: load `tail_chunk` after `tail` so if a
                // concurrent boundary install advanced `tail_chunk`, the CAS on
                // `tail` below is guaranteed to fail and we never dereference it.
                let chunk = queue.tail_chunk.load(Ordering::Acquire);
                match queue.tail.compare_exchange_weak(
                    pos,
                    pos + count,
                    Ordering::SeqCst,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        debug_assert!(!chunk.is_null());
                        // SAFETY: CAS succeeded from `pos` (non-boundary, non-cold), so `chunk` is
                        // the live tail chunk covering `pos` and cannot be retired before `ready` is set.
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
            raw_tail = if retry.spin_for_tail(actual) {
                queue.tail.load(Ordering::Acquire)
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
    /// `(chunk, pos)` must come from a successful `reserve_positions` on this
    /// mailbox; `chunk` remains alive until the consumer reads `ready[off] == 1`.
    unsafe fn publish_position(&self, chunk: *mut Chunk, pos: usize, message: Envelope) {
        let off = pos & MAILBOX_CHUNK_MASK;
        // SAFETY: Caller reserved `(chunk, pos)` exclusively; `chunk` stays alive until `ready[off]` publishes.
        unsafe {
            (*(*chunk).slots[off].get()).write(message);
            (*chunk).ready[off].store(1, Ordering::Release);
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
        let (chunk, pos) = match self.reserve_fast_position(closed) {
            Ok(position) => position,
            Err(error) => return Err((error, message)),
        };
        // SAFETY: `(chunk, pos)` was just reserved by `reserve_fast_position` on this mailbox.
        unsafe {
            self.publish_position(chunk, pos, message);
        }
        Ok(self.mark_published(pos))
    }

    #[inline]
    fn reserve_fast_position(
        &self,
        closed: &AtomicBool,
    ) -> Result<(*mut Chunk, usize), FastPushError> {
        if closed.load(Ordering::Acquire) || self.is_stopping() || self.is_retired() {
            return Err(FastPushError::ClosedOrStopped);
        }
        self.reserve_positions::<false>(1)
            .ok_or(FastPushError::ResourceExhausted)
    }

    #[inline]
    pub(in crate::scheduler) fn try_send_scalar(
        &self,
        closed: &AtomicBool,
        handler: &HandlerId,
        arguments: &[i64],
        max_steps: u64,
    ) -> Result<Option<bool>, crate::RuntimeError> {
        let account = &self.inner.account;
        let result = if arguments.len() <= crate::message_values::INLINE_MESSAGE_ARGUMENTS {
            let bytes = size_of::<Envelope>() as u64;
            account.reserve_envelope_raw(bytes)?;
            match self.reserve_fast_position(closed) {
                Ok((chunk, pos)) => {
                    let message = Envelope::inline_send(handler, arguments, max_steps);
                    // SAFETY: `(chunk, pos)` was just reserved by `reserve_fast_position` on this mailbox.
                    unsafe { self.publish_position(chunk, pos, message) };
                    return Ok(Some(self.mark_published(pos)));
                }
                Err(error) => {
                    account.release_envelope_raw(bytes, 1, false);
                    Err(error)
                }
            }
        } else {
            let message = envelope_precopied(account, handler, arguments, max_steps, Reply::NONE)?;
            self.try_push_fast(closed, message)
        };
        match result {
            Ok(active) => Ok(Some(active)),
            Err(FastPushError::ClosedOrStopped) => Ok(None),
            Err(FastPushError::ResourceExhausted) => {
                Err(crate::RuntimeError::ResourceExhausted(account.exhaustion(
                    crate::ResourceDimension::Bytes,
                    SharedMailboxInner::CHUNK_BYTES,
                )))
            }
        }
    }

    #[inline]
    fn mark_published(&self, pos: usize) -> bool {
        // Pair with `release_active_if_empty_owner`'s `SeqCst` store/load:
        // `reserve_positions` already published `tail` with `SeqCst`, so a
        // `SeqCst` load of `active_or_queued` forms a complete Dekker pair
        // without an extra full `fence(SeqCst)`. Under sustained load the flag
        // stays set, avoiding an RMW on this contended line for every hot push.
        if self.inner.active_or_queued.load(Ordering::SeqCst) {
            return true;
        }
        let was_active = self.inner.active_or_queued.swap(true, Ordering::AcqRel);
        if !was_active && pos & (crate::latency::SCHEDULE_SAMPLE_EVERY - 1) == 0 {
            self.inner
                .ready_at_us
                .store(crate::latency::monotonic_us32(), Ordering::Relaxed);
        }
        was_active
    }

    pub(in crate::scheduler) fn push_batch<const ARITY: usize>(
        &self,
        handler: &HandlerId,
        rows: &[[i64; ARITY]],
        max_steps: u64,
    ) -> Result<(usize, bool), crate::RuntimeError> {
        if !(1..=MAILBOX_CHUNK_SIZE).contains(&rows.len())
            || ARITY > crate::message_values::INLINE_MESSAGE_ARGUMENTS
        {
            return Err(crate::RuntimeError::InvalidArguments(
                "expected 1..=8 rows of up to four scalars",
            ));
        }
        let account = &self.inner.account;
        let bytes = size_of::<Envelope>() as u64;
        let requested = rows.len();
        account
            .reserve_packed_status(bytes * requested as u64, requested as u64, 0)
            .map_err(crate::RuntimeError::ResourceExhausted)?;
        let Some((chunk, pos)) = self.reserve_positions::<true>(requested) else {
            account.release_envelope_raw(bytes * requested as u64, requested as u64, false);
            return Err(crate::RuntimeError::ResourceExhausted(account.exhaustion(
                crate::ResourceDimension::Bytes,
                SharedMailboxInner::CHUNK_BYTES,
            )));
        };
        let count = prefix_len(pos, requested);
        if count != requested {
            let extra = (requested - count) as u64;
            account.release_envelope_raw(bytes * extra, extra, false);
        }
        let start = pos & MAILBOX_CHUNK_MASK;
        for (offset, row) in rows[..count].iter().enumerate().rev() {
            let envelope = Envelope::inline_send(handler, row, max_steps);
            // SAFETY: `reserve_positions` reserved `start..start + count` inside `chunk`, which stays
            // live until the consumer observes `ready[start + offset] == 1`.
            unsafe {
                (*(*chunk).slots[start + offset].get()).write(envelope);
                (*chunk).ready[start + offset].store(1, Ordering::Release);
            }
        }
        self.inner.shared.gauge.add(count as i64);
        Ok((count, self.mark_published(pos)))
    }

    pub(in crate::scheduler) fn push(&self, message: Envelope) -> Result<(), crate::RuntimeError> {
        match self.push_admitted(message) {
            None => Ok(()),
            Some(rejected) => {
                rejected.discard(&self.inner.account, &self.inner.shared.replies);
                Err(crate::RuntimeError::ResourceExhausted(
                    self.inner.account.exhaustion(
                        crate::ResourceDimension::Bytes,
                        SharedMailboxInner::CHUNK_BYTES,
                    ),
                ))
            }
        }
    }

    /// Enqueues one envelope; returns it back when the mailbox cannot take
    /// another ring chunk within its byte quota.
    pub(in crate::scheduler) fn push_admitted(&self, message: Envelope) -> Option<Envelope> {
        let Some((chunk, pos)) = self.reserve_positions::<false>(1) else {
            return Some(message);
        };
        // SAFETY: `(chunk, pos)` was just reserved by `reserve_positions` on this mailbox.
        unsafe {
            self.publish_position(chunk, pos, message);
        }
        None
    }

    /// Owner-only: resolves the chunk containing `pos`, advancing `first_chunk`
    /// and recycling/freeing every fully-consumed chunk crossed along the way.
    ///
    /// # Safety
    /// Caller must have exclusive consumer ownership and know `pos < tail`.
    pub(super) unsafe fn ensure_head_chunk(&self, pos: usize) -> *mut Chunk {
        let mut backoff = locks::Backoff::new();
        loop {
            // SAFETY: Caller upholds exclusive consumer ownership for `pos < tail`.
            if let Some(chunk) = unsafe { self.try_head_chunk(pos) } {
                return chunk;
            }
            backoff.snooze();
        }
    }

    /// Owner-only non-blocking variant of `ensure_head_chunk`.
    ///
    /// # Safety
    /// Caller must have exclusive consumer ownership of this mailbox.
    unsafe fn try_head_chunk(&self, pos: usize) -> Option<*mut Chunk> {
        let first = &self.inner.queue().first_chunk;
        let mut chunk = first.load(Ordering::Acquire);
        if chunk.is_null() {
            return None;
        }
        // SAFETY: Exclusive consumer owns `first_chunk` and every linked successor; no producer
        // touches a chunk once `next` is published and all prior slots have been consumed.
        unsafe {
            while pos >= (*chunk).base + MAILBOX_CHUNK_SIZE {
                let next = (*chunk).next.load(Ordering::Acquire);
                if next.is_null() {
                    return None;
                }
                first.store(next, Ordering::Release);
                self.inner.recycle_or_free_chunk(chunk);
                chunk = next;
            }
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
        self.pop_with_budget(CLAIM_PREFETCH)
    }

    fn pop_with_budget(&self, remaining: usize) -> Envelope {
        // SAFETY: Caller holds exclusive consumer ownership of `stash`.
        let stashed = unsafe {
            (*self.inner.queue().stash.get())
                .as_deref_mut()
                .and_then(|buf| buf.messages.pop_front())
        };
        let message = match stashed {
            Some(message) => message,
            None => {
                // SAFETY: Exclusive consumer owns `head` and `chunk`; `ready[off]` Acquire-synchronizes
                // with the producer's slot initialization before `assume_init_read`.
                let (pos, message) = unsafe {
                    let pos = *self.inner.queue().head.get();
                    let chunk = self.ensure_head_chunk(pos);
                    let off = pos & MAILBOX_CHUNK_MASK;
                    let ready = &(*chunk).ready[off];
                    let mut backoff = locks::Backoff::new();
                    while ready.load(Ordering::Acquire) == 0 {
                        backoff.snooze();
                    }
                    (pos, (*(*chunk).slots[off].get()).assume_init_read())
                };
                self.prefetch(pos + 1, remaining);
                message
            }
        };
        self.finish_pop(message)
    }

    #[inline]
    fn finish_pop(&self, message: Envelope) -> Envelope {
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
        let counter = &self.inner.queue().popped;
        let popped = counter.load(Ordering::Relaxed);
        counter.store(popped + by, Ordering::Release);
        self.inner.shared.gauge.add(-(by as i64));
    }

    /// Owner-only: moves up to `prefetch_limit - 1` published envelopes starting at
    /// logical position `head` from the ring into the private stash. This is
    /// owner-private bookkeeping: observers see only `tail` and `popped`, and
    /// the moved messages are still unpopped, so nothing is published here.
    fn prefetch(&self, head: usize, remaining: usize) {
        let limit = usize::from(self.inner.prefetch_limit);
        // SAFETY: Caller holds exclusive consumer ownership of `head`.
        unsafe { *self.inner.queue().head.get() = head };
        let tail = self.inner.tail_pos();
        if limit <= 1 || remaining <= 1 || head >= tail {
            return;
        }
        let mut moved = 0usize;
        // SAFETY: Caller holds exclusive consumer ownership of `stash`.
        let stash_slot = unsafe { &mut *self.inner.queue().stash.get() };
        if stash_slot.is_none() && tail - head >= 4 && remaining >= 4 {
            *stash_slot = Prefetch::try_new(&self.inner.account, limit);
        }
        let Some(stash) = stash_slot.as_deref_mut() else {
            return;
        };
        // SAFETY: Exclusive consumer owns `first_chunk`, `head`, and reads each slot once after `ready[off]` acquires.
        unsafe {
            for pos in head..head.saturating_add(limit.min(remaining) - 1).min(tail) {
                let Some(chunk) = self.try_head_chunk(pos) else {
                    break;
                };
                let off = pos & MAILBOX_CHUNK_MASK;
                if (*chunk).ready[off].load(Ordering::Acquire) == 0 {
                    break;
                }
                stash
                    .messages
                    .push_back((*(*chunk).slots[off].get()).assume_init_read());
                moved += 1;
            }
            let new_head = head + moved;
            // If we stopped right on a chunk boundary and the successor chunk is
            // already linked, recycle the finished chunk eagerly so burst memory
            // drops as soon as the consumer drains each chunk.
            let _ = self.try_head_chunk(new_head);
            *self.inner.queue().head.get() = new_head;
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
        // SAFETY: Caller holds exclusive consumer ownership of `stash`, `head`, and `first_chunk`;
        // `ready[off]` Acquire-synchronizes with slot initialization before `assume_init_ref`.
        unsafe {
            if let Some(stashed) = (*self.inner.queue().stash.get())
                .as_deref()
                .and_then(|buf| buf.messages.front())
            {
                return Some(stashed);
            }
            let pos = *self.inner.queue().head.get();
            let chunk = self.try_head_chunk(pos)?;
            let off = pos & MAILBOX_CHUNK_MASK;
            if (*chunk).ready[off].load(Ordering::Acquire) == 0 {
                return None;
            }
            Some((*(*chunk).slots[off].get()).assume_init_ref())
        }
    }

    pub(in crate::scheduler) fn front_is_fast(&self) -> bool {
        self.front_message().is_some_and(Envelope::fast_eligible)
    }

    /// Owner-only batch pop: pops the next fast-eligible envelope when at least
    /// `threshold` messages are queued and the actor is not stopping.
    pub(in crate::scheduler) fn try_pop_batch_fast(
        &self,
        threshold: usize,
        remaining: usize,
    ) -> Option<Envelope> {
        if self.inner.stopping.load(Ordering::Relaxed) {
            return None;
        }
        // SAFETY: Caller holds exclusive consumer ownership of `stash`.
        if let Some(stash) = unsafe { (*self.inner.queue().stash.get()).as_deref_mut() }
            && let Some(front) = stash.messages.front()
        {
            if !front.fast_eligible()
                || (stash.messages.len() < threshold && self.queued() < threshold)
            {
                return None;
            }
            return Some(self.finish_pop(stash.messages.pop_front()?));
        }
        if self.queued() < threshold || !self.front_message()?.fast_eligible() {
            return None;
        }
        Some(self.pop_with_budget(remaining))
    }

    #[cfg(any(test, feature = "transfer-probe"))]
    pub(crate) fn stash_capacity(&self) -> usize {
        let Some(queue) = self.inner.active_queue() else {
            return 0;
        };
        // SAFETY: Test/probe caller inspects `stash` only while quiescent or as the consumer.
        unsafe {
            (*queue.stash.get())
                .as_deref()
                .map_or(0, |buf| buf.messages.capacity())
        }
    }

    /// Owner-only: return the last claim before releasing the consumer.
    pub(in crate::scheduler) fn restore(&self, message: Envelope) {
        // SAFETY: Caller holds exclusive consumer ownership of `stash`.
        let stash_slot = unsafe { &mut *self.inner.queue().stash.get() };
        if let Some(stash) = stash_slot.as_deref_mut() {
            debug_assert!(stash.messages.len() < stash.messages.capacity());
            stash.messages.push_front(message);
        } else {
            // Without a stash prefetch never crosses the claimed slot. Only
            // the consumer touches its data after the producer marked it ready.
            // SAFETY: Exclusive consumer owns `head` and `first_chunk`, whose base matches `*head - 1`.
            unsafe {
                let head = &mut *self.inner.queue().head.get();
                *head -= 1;
                let chunk = self.inner.queue().first_chunk.load(Ordering::Acquire);
                debug_assert_eq!((*chunk).base, *head & !MAILBOX_CHUNK_MASK);
                (*(*chunk).slots[*head & MAILBOX_CHUNK_MASK].get()).write(message);
            }
        }
        let popped = self.inner.queue().popped.load(Ordering::Relaxed);
        debug_assert!(popped > 0);
        self.inner
            .queue()
            .popped
            .store(popped - 1, Ordering::Release);
        self.inner.shared.gauge.add(1);
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn with_slot0_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> R {
        let chunk = self.inner.queue().first_chunk.load(Ordering::Acquire);
        assert!(!chunk.is_null(), "first mailbox chunk allocated");
        // SAFETY: Test caller ensures slot 0 of `first_chunk` is initialized and unpopped.
        f(&unsafe { (*(*chunk).slots[0].get()).assume_init_ref() }
            .bytes()
            .data)
    }

    #[cfg(test)]
    pub(in crate::scheduler) fn allocated_chunks(&self) -> usize {
        self.inner.active_queue().map_or(0, |queue| {
            queue.chunk_tokens.load(Ordering::Acquire) as usize
        })
    }
}
