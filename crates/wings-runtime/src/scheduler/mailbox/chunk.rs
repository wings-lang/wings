use super::*;
use std::sync::atomic::{AtomicPtr, AtomicU8};

pub(in crate::scheduler) const MAILBOX_CHUNK_SHIFT: usize = 3;
pub(in crate::scheduler) const MAILBOX_CHUNK_SIZE: usize = 1 << MAILBOX_CHUNK_SHIFT;
pub(super) const MAILBOX_CHUNK_MASK: usize = MAILBOX_CHUNK_SIZE - 1;

impl SharedMailbox {
    pub(in crate::scheduler) fn trim_if_idle(&self) -> bool {
        self.trim_unowned(&mut self.exec_lock(), true)
    }

    fn trim_unowned(&self, exec: &mut ActorExecState, explicit: bool) -> bool {
        if exec.owner().is_some() || exec.queued() || exec.retired() || !self.owner_is_empty() {
            return false;
        }
        let mut reclaimed = false;
        if exec.has_live_heap() {
            let idle_us = self.inner.active_queue().map_or(0, |queue| {
                let since = queue.idle_since_us.load(Ordering::Relaxed);
                if since != 0 {
                    crate::latency::monotonic_us32().wrapping_sub(since)
                } else {
                    0
                }
            });
            if explicit || idle_us >= 50_000 {
                let is_ref_state = self.inner.module.manifest().state.is_reference();
                reclaimed |= exec.hibernate_and_park_heap(is_ref_state, explicit);
            } else if exec
                .live_heap()
                .is_some_and(|heap| !heap.needs_idle_hibernate())
            {
                // Evicted from `warm_mailboxes` under >1024 working-set churn
                // with an already-clean small heap (e.g. cold actor woken for a
                // single read-only handler): park directly without triggering GC.
                reclaimed |= exec.park_heap();
            }
        }
        reclaimed |= self.trim_empty_tail();
        reclaimed
    }

    pub(in crate::scheduler) fn trim_empty_tail(&self) -> bool {
        self.detach_empty_tail(false)
    }

    pub(super) fn release_idle_chunks(&self) {
        self.inner.release_spare_chunk();
        let pos = self.inner.queue().popped.load(Ordering::Relaxed);
        if pos == 1 {
            self.trim_empty_tail();
        } else if pos != 0 && pos & MAILBOX_CHUNK_MASK == 0 {
            self.detach_empty_tail(true);
        }
    }

    pub(super) fn detach_empty_tail(&self, recycle: bool) -> bool {
        let inner = &self.inner;
        let Some(queue) = inner.active_queue() else {
            return false;
        };
        let pos = queue.popped.load(Ordering::Relaxed);
        if pos == 0
            || inner
                .queue()
                .tail
                .compare_exchange(
                    pos,
                    pos | TAIL_LOCK_BIT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_err()
        {
            return false;
        }
        // Exclusive consumer ownership and an unchanged empty tail exclude reserved slots.
        // The cold tag invalidates a delayed producer's CAS even at the same position.
        let chunk = inner
            .queue()
            .tail_chunk
            .swap(std::ptr::null_mut(), Ordering::Relaxed);
        inner
            .queue()
            .first_chunk
            .store(std::ptr::null_mut(), Ordering::Relaxed);
        let released = if recycle {
            debug_assert_eq!(pos & MAILBOX_CHUNK_MASK, 0);
            let prev = inner.queue().spare_chunk.swap(chunk, Ordering::AcqRel);
            #[cfg(feature = "transfer-probe")]
            {
                if !prev.is_null() {
                    crate::scheduler::pool_probe::record_chunk_release_spare();
                }
                if !chunk.is_null() {
                    crate::scheduler::pool_probe::record_chunk_recycle_cached();
                }
            }
            if !prev.is_null() {
                inner.free_chunk(prev);
            }
            !chunk.is_null()
        } else {
            let detached = if chunk.is_null() {
                let spare = inner
                    .queue()
                    .spare_chunk
                    .swap(std::ptr::null_mut(), Ordering::AcqRel);
                #[cfg(feature = "transfer-probe")]
                if !spare.is_null() {
                    crate::scheduler::pool_probe::record_chunk_release_spare();
                }
                spare
            } else {
                chunk
            };
            if !detached.is_null() {
                inner.free_chunk(detached);
            }
            !detached.is_null()
        };
        // At a boundary producers acquire the tail lock before reading any chunk pointer.
        let tag = if recycle { 0 } else { TAIL_COLD_BIT };
        inner.queue().tail.store(pos | tag, Ordering::Release);
        released
    }
}

impl Shared {
    pub(in crate::scheduler) fn cool_mailbox(&self, worker: usize, mailbox: &SharedMailbox) {
        if !mailbox.inner.module.manifest().uses_heap
            && mailbox.inner.queue().popped.load(Ordering::Relaxed) <= 1
        {
            return;
        }
        let pid = mailbox.inner.pid();
        let (recent, dirty) = self.run_queues.warm_mailbox_state(worker);
        let idx = pid.slot as usize % recent.len();
        let entry = &recent[idx];
        let key = (u64::from(pid.generation) << 32) | u64::from(pid.slot);
        if entry.load(Ordering::Relaxed) == key {
            return;
        }
        let previous = entry.swap(key, Ordering::Relaxed);
        let chunk_bit = 1u16 << (idx >> 6);
        if (dirty.load(Ordering::Relaxed) & chunk_bit) == 0 {
            dirty.fetch_or(chunk_bit, Ordering::Release);
        }
        if previous == 0 {
            return;
        }
        let old = SchedulerPid {
            scheduler: pid.scheduler,
            slot: previous as u32,
            generation: (previous >> 32) as u32,
        };
        if let Some(slot) = self.fast_slots.get(old.slot as usize) {
            slot.with_mailbox(old.generation, self.fast_slot_contention(), |previous| {
                let inner = &previous.inner;
                if inner.exec_locked.try_lock() {
                    previous.trim_unowned(&mut ActorExecGuard { inner }, false);
                }
            });
        }
    }

    pub(in crate::scheduler) fn drain_warm_mailboxes(&self, worker: usize) {
        let (entries, dirty_bits) = self.run_queues.warm_mailbox_state(worker);
        if dirty_bits.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut dirty = dirty_bits.swap(0, Ordering::Acquire);
        while dirty != 0 {
            let chunk = dirty.trailing_zeros() as usize;
            dirty &= dirty - 1;
            let start = chunk * 64;
            let end = (start + 64).min(entries.len());
            for entry in &entries[start..end] {
                if entry.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                let previous = entry.swap(0, Ordering::Relaxed);
                if previous == 0 {
                    continue;
                }
                let slot_idx = previous as u32 as usize;
                let generation = (previous >> 32) as u32;
                if let Some(slot) = self.fast_slots.get(slot_idx) {
                    slot.with_mailbox(generation, self.fast_slot_contention(), |mailbox| {
                        let inner = &mailbox.inner;
                        if inner.exec_locked.try_lock() {
                            mailbox.trim_unowned(&mut ActorExecGuard { inner }, false);
                        }
                    });
                }
            }
        }
    }
}

/// Fixed-size FIFO chunk for the bounded chunked-list MPSC mailbox.
///
/// Slots are written once per chunk lifetime (monotonic positions `base..base+8`)
/// and consumed in order; once the consumer finishes slot `7` and observes
/// `next != null`, no producer can reference the chunk again, so it is either
/// recycled through `spare_chunk` or freed and refunded immediately.
#[repr(C)]
pub(in crate::scheduler) struct Chunk {
    pub(super) base: usize,
    pub(super) next: AtomicPtr<Chunk>,
    pub(super) ready: [AtomicU8; MAILBOX_CHUNK_SIZE],
    pub(super) slots: [UnsafeCell<std::mem::MaybeUninit<Envelope>>; MAILBOX_CHUNK_SIZE],
}

// SAFETY: `Chunk` owns `Envelope` (`Send`) slots written once and consumed once across threads.
unsafe impl Send for Chunk {}
// SAFETY: Each `slots[i]` is written once before `ready[i]` releases and read once after `ready[i]` acquires.
unsafe impl Sync for Chunk {}

impl SharedMailboxInner {
    pub(in crate::scheduler) const CHUNK_BYTES: u64 = std::mem::size_of::<Chunk>() as u64;

    /// Bytes currently charged for dynamically allocated chunks beyond the
    /// single chunk pre-paid at spawn time.
    #[cfg(test)]
    pub(in crate::scheduler) fn growth_charged_bytes(&self) -> u64 {
        self.active_queue().map_or(0, |queue| {
            queue.chunk_tokens.load(Ordering::Acquire).saturating_sub(1) as u64 * Self::CHUNK_BYTES
        })
    }

    /// Acquires a chunk initialized for `base`, reusing `spare_chunk` first and
    /// otherwise allocating and charging a fresh chunk.
    pub(super) fn acquire_chunk(&self, base: usize) -> *mut Chunk {
        #[cfg(feature = "transfer-probe")]
        crate::scheduler::pool_probe::record_chunk_acquire_attempt();
        if !self.queue().spare_chunk.load(Ordering::Relaxed).is_null() {
            let spare = self
                .queue()
                .spare_chunk
                .swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !spare.is_null() {
                #[cfg(feature = "transfer-probe")]
                crate::scheduler::pool_probe::record_chunk_spare_hit();
                // SAFETY: `spare` was atomically detached from `spare_chunk` with all slots already consumed.
                unsafe {
                    Self::reset_chunk(spare, base);
                }
                return spare;
            }
        }
        self.alloc_chunk(base)
    }

    /// # Safety
    /// `chunk` must be a uniquely owned, valid `Chunk` allocation whose slots contain no live `Envelope`s.
    #[inline]
    unsafe fn reset_chunk(chunk: *mut Chunk, base: usize) {
        // SAFETY: Caller guarantees exclusive ownership of `chunk`.
        unsafe {
            (*chunk).base = base;
            (*chunk).next.store(std::ptr::null_mut(), Ordering::Relaxed);
            (*chunk).ready = [const { AtomicU8::new(0) }; MAILBOX_CHUNK_SIZE];
        }
    }

    #[cold]
    #[inline(never)]
    fn alloc_chunk(&self, base: usize) -> *mut Chunk {
        let layout = std::alloc::Layout::new::<Chunk>();
        // Fast path: claim the single chunk pre-paid by `reserve_actor` when no
        // chunk is currently live.
        if self.queue().chunk_tokens.load(Ordering::Relaxed) == 0
            && self
                .queue()
                .chunk_tokens
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            // SAFETY: `Chunk` has non-zero size (`layout.size() > 0`).
            let raw = unsafe { std::alloc::alloc(layout) }.cast::<Chunk>();
            if raw.is_null() {
                let prev = self.queue().chunk_tokens.fetch_sub(1, Ordering::AcqRel);
                if prev >= 2 {
                    self.account.refund_bytes(Self::CHUNK_BYTES);
                }
                return std::ptr::null_mut();
            }
            // SAFETY: `raw` is a fresh non-null allocation with `Layout::new::<Chunk>()`.
            unsafe {
                Self::init_chunk(raw, base);
            }
            #[cfg(feature = "transfer-probe")]
            crate::scheduler::pool_probe::record_chunk_alloc(raw as usize);
            return raw;
        }
        // Dynamic path: reserve bytes before incrementing `chunk_tokens` so any
        // concurrent `free_chunk` observing `prev >= 2` is guaranteed never to
        // underflow the account.
        let Ok(charge) = self.account.reserve_bytes(Self::CHUNK_BYTES) else {
            return std::ptr::null_mut();
        };
        // SAFETY: `Chunk` has non-zero size (`layout.size() > 0`).
        let raw = unsafe { std::alloc::alloc(layout) }.cast::<Chunk>();
        if raw.is_null() {
            return std::ptr::null_mut();
        }
        // SAFETY: `raw` is a fresh non-null allocation with `Layout::new::<Chunk>()`.
        unsafe {
            Self::init_chunk(raw, base);
        }
        let prev = self.queue().chunk_tokens.fetch_add(1, Ordering::AcqRel);
        if prev >= 1 {
            // Released by `free_chunk` when `chunk_tokens` drops.
            charge.into_raw_bytes();
        }
        // If `prev == 0`, the pre-paid slot freed up while we were reserving;
        // dropping `charge` immediately refunds the dynamic reservation.
        #[cfg(feature = "transfer-probe")]
        crate::scheduler::pool_probe::record_chunk_alloc(raw as usize);
        raw
    }

    /// # Safety
    /// `raw` must be a non-null, uniquely owned allocation matching `Layout::new::<Chunk>()`.
    #[inline]
    unsafe fn init_chunk(raw: *mut Chunk, base: usize) {
        // SAFETY: Caller guarantees `raw` is valid and aligned for writing a `Chunk`.
        unsafe {
            raw.write(Chunk {
                base,
                next: AtomicPtr::new(std::ptr::null_mut()),
                ready: [const { AtomicU8::new(0) }; MAILBOX_CHUNK_SIZE],
                slots: [const { UnsafeCell::new(std::mem::MaybeUninit::uninit()) };
                    MAILBOX_CHUNK_SIZE],
            });
        }
    }

    /// Retires a fully-consumed chunk whose successor is already live: caches
    /// it in `spare_chunk` for zero-alloc reuse, or frees and refunds it
    /// immediately when a spare is already cached.
    #[inline]
    pub(super) fn recycle_or_free_chunk(&self, chunk: *mut Chunk) {
        if self
            .queue()
            .spare_chunk
            .compare_exchange(
                std::ptr::null_mut(),
                chunk,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_err()
        {
            #[cfg(feature = "transfer-probe")]
            crate::scheduler::pool_probe::record_chunk_recycle_dropped();
            self.free_chunk(chunk);
        } else {
            #[cfg(feature = "transfer-probe")]
            crate::scheduler::pool_probe::record_chunk_recycle_cached();
        }
    }

    /// Releases the cached spare chunk (if any) and refunds its bytes.
    #[inline]
    pub(super) fn release_spare_chunk(&self) {
        if self.queue().spare_chunk.load(Ordering::Relaxed).is_null() {
            return;
        }
        let spare = self
            .queue()
            .spare_chunk
            .swap(std::ptr::null_mut(), Ordering::AcqRel);
        if !spare.is_null() {
            #[cfg(feature = "transfer-probe")]
            crate::scheduler::pool_probe::record_chunk_release_spare();
            self.free_chunk(spare);
        }
    }

    #[cold]
    #[inline(never)]
    pub(super) fn free_chunk(&self, chunk: *mut Chunk) {
        #[cfg(feature = "transfer-probe")]
        crate::scheduler::pool_probe::record_chunk_free(chunk as usize);
        let layout = std::alloc::Layout::new::<Chunk>();
        // SAFETY: `chunk` was allocated with `layout` in `alloc_chunk`, all live envelopes were
        // drained, and no producer or consumer holds a reference to it anymore.
        unsafe {
            std::alloc::dealloc(chunk.cast::<u8>(), layout);
        }
        let prev = self.queue().chunk_tokens.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev >= 1);
        if prev >= 2 {
            self.account.refund_bytes(Self::CHUNK_BYTES);
        }
    }
}
