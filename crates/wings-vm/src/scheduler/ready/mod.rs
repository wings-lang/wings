mod intrusive;
mod queues;
mod wake;

use intrusive::IntrusiveReadyQueue;
pub(super) use queues::RunQueues;
pub(super) use wake::{WakeSignal, WorkerWakeHub};

use super::*;
use std::sync::OnceLock;
use std::sync::atomic::AtomicPtr;
use std::thread::Thread;

pub(super) const WAKE_GLOBAL_BIT: u32 = 1 << 31;
const MAX_STEAL_BATCH: usize = 16;
const MAX_LIFO_STREAK: u8 = 3;
const WAKE_PEER_THRESHOLD: usize = 20;

/// Cache-line isolated per-worker run queue (BEAM `ErtsRunQueue` + lock-free
/// single-slot fast handoff + Go/Tokio-style bounded LIFO slot + zero-allocation
/// intrusive overflow list). 0 <-> 1 transitions bypass `lock` and global
/// `ready_mask` completely; `ready_mask` worker bits are published only when a
/// queue becomes stealable (`len >= STEAL_THRESHOLD` or `urgent`).
#[cfg_attr(
    all(target_arch = "aarch64", target_vendor = "apple"),
    repr(C, align(128))
)]
#[cfg_attr(
    not(all(target_arch = "aarch64", target_vendor = "apple")),
    repr(C, align(64))
)]
pub(super) struct WorkerRunQueue {
    // Shared cross-worker handoff & overflow queue on their own cache line.
    fast_slot: AtomicPtr<SharedMailboxInner>,
    queue_len: AtomicUsize,
    lock: AtomicBool,
    queue: UnsafeCell<IntrusiveReadyQueue>,
    // Owner-hot fields isolated onto a separate cache line to avoid false
    // sharing with cross-worker `fast_slot` pushes and steal checks.
    lifo_slot: CachePadded<AtomicPtr<SharedMailboxInner>>,
    pub(super) active: AtomicU32,
    urgent: AtomicBool,
    lifo_streak: UnsafeCell<u8>,
    completed_messages: CachePadded<AtomicU64>,
    failed_messages: AtomicU64,
    pub(super) steal_threshold: usize,
    warm_mailboxes: [AtomicU64; 128],
}

// Safety: `lifo_slot` and `fast_slot` own `Arc::into_raw` pointers exchanged
// atomically; `lifo_streak` is accessed solely by the owning worker in `pop`;
// `queue` is only accessed while `lock` is held with Acquire/Release ordering.
unsafe impl Send for WorkerRunQueue {}
unsafe impl Sync for WorkerRunQueue {}

impl Drop for WorkerRunQueue {
    fn drop(&mut self) {
        let lifo_raw = *self.lifo_slot.get_mut();
        if !lifo_raw.is_null() {
            // Safety: `lifo_raw` was produced by `Arc::into_raw` in `push_lifo`.
            unsafe {
                drop(Arc::from_raw(lifo_raw));
            }
        }
        let raw = *self.fast_slot.get_mut();
        if !raw.is_null() {
            // Safety: `raw` was produced by `Arc::into_raw` in `push`/`remove_slot`.
            unsafe {
                drop(Arc::from_raw(raw));
            }
        }
    }
}

impl WorkerRunQueue {
    fn new(steal_threshold: usize) -> Self {
        Self {
            fast_slot: AtomicPtr::new(std::ptr::null_mut()),
            queue_len: AtomicUsize::new(0),
            lock: AtomicBool::new(false),
            queue: UnsafeCell::new(IntrusiveReadyQueue::new()),
            lifo_slot: CachePadded(AtomicPtr::new(std::ptr::null_mut())),
            active: AtomicU32::new(0),
            urgent: AtomicBool::new(false),
            lifo_streak: UnsafeCell::new(0),
            completed_messages: CachePadded(AtomicU64::new(0)),
            failed_messages: AtomicU64::new(0),
            steal_threshold,
            warm_mailboxes: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    #[inline]
    fn len(&self, ordering: Ordering) -> usize {
        usize::from(!self.lifo_slot.load(ordering).is_null())
            + usize::from(!self.fast_slot.load(ordering).is_null())
            + self.queue_len.load(ordering)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.lifo_slot.load(Ordering::Acquire).is_null()
            && self.fast_slot.load(Ordering::Acquire).is_null()
            && self.queue_len.load(Ordering::Acquire) == 0
    }

    #[inline]
    fn is_empty_seqcst(&self) -> bool {
        self.lifo_slot.load(Ordering::SeqCst).is_null()
            && self.fast_slot.load(Ordering::SeqCst).is_null()
            && self.queue_len.load(Ordering::SeqCst) == 0
    }

    /// Dekker-safe bit clear: `fetch_and(SeqCst)` + `is_empty_seqcst()`
    /// pairs with `publish_ready`'s `fence(SeqCst)` so a racing producer on
    /// weakly ordered architectures (ARM64) cannot observe a stale `1` bit
    /// while this consumer observes an empty queue.
    #[inline]
    fn mark_urgent_ready(&self, ready_mask: &AtomicU32, bit: u32) {
        self.urgent.store(true, Ordering::Release);
        Self::publish_ready(ready_mask, bit);
    }

    #[inline]
    fn is_urgent(&self) -> bool {
        self.urgent.load(Ordering::Acquire)
    }

    #[inline]
    fn clear_ready_if_empty(&self, ready_mask: &AtomicU32, bit: u32) -> bool {
        if self.urgent.load(Ordering::Relaxed) {
            self.urgent.store(false, Ordering::Relaxed);
        }
        ready_mask.fetch_and(!bit, Ordering::SeqCst);
        if !self.is_empty_seqcst() {
            ready_mask.fetch_or(bit, Ordering::Release);
            return false;
        }
        true
    }

    /// Dekker-safe bit publish paired with `clear_ready_if_empty`.
    #[inline]
    fn publish_ready(ready_mask: &AtomicU32, bit: u32) {
        std::sync::atomic::fence(Ordering::SeqCst);
        if (ready_mask.load(Ordering::Relaxed) & bit) == 0 {
            ready_mask.fetch_or(bit, Ordering::Release);
        }
    }

    fn push_lifo(
        &self,
        mailbox: SharedMailbox,
        ready_mask: &AtomicU32,
        bit: u32,
        replace: bool,
    ) -> (bool, bool) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        let prev = if replace {
            self.lifo_slot.swap(raw, Ordering::SeqCst)
        } else {
            let empty = std::ptr::null_mut();
            if self
                .lifo_slot
                .compare_exchange(empty, raw, Ordering::SeqCst, Ordering::Relaxed)
                .is_err()
            {
                let inner = unsafe { Arc::from_raw(raw) };
                return self.push(SharedMailbox { inner }, ready_mask, bit);
            }
            empty
        };
        if prev.is_null() {
            let qlen = self.queue_len.load(Ordering::Relaxed);
            let fast_empty = self.fast_slot.load(Ordering::Relaxed).is_null();
            let fifo_empty = fast_empty && qlen == 0;
            let total = 1 + usize::from(!fast_empty) + qlen;
            if total >= self.steal_threshold {
                Self::publish_ready(ready_mask, bit);
            }
            let congested = total >= self.steal_threshold.max(WAKE_PEER_THRESHOLD);
            return (fifo_empty, congested);
        }
        // Demote the displaced local wakeup to FIFO where peers can steal it.
        let displaced = SharedMailbox {
            inner: unsafe { Arc::from_raw(prev) },
        };
        let (_, congested) = self.push(displaced, ready_mask, bit);
        (false, congested)
    }

    fn push(&self, mailbox: SharedMailbox, ready_mask: &AtomicU32, bit: u32) -> (bool, bool) {
        if self.queue_len.load(Ordering::Relaxed) == 0 {
            let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
            if self
                .fast_slot
                .compare_exchange(
                    std::ptr::null_mut(),
                    raw,
                    Ordering::SeqCst,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                let qlen = self.queue_len.load(Ordering::Relaxed);
                let total =
                    1 + qlen + usize::from(!self.lifo_slot.load(Ordering::Relaxed).is_null());
                if total >= self.steal_threshold {
                    Self::publish_ready(ready_mask, bit);
                }
                let congested = total >= self.steal_threshold.max(WAKE_PEER_THRESHOLD);
                return (true, congested);
            }
            let mailbox = SharedMailbox {
                // Safety: CAS failed so ownership of `raw` remains here.
                inner: unsafe { Arc::from_raw(raw) },
            };
            return self.push_overflow(mailbox, ready_mask, bit);
        }
        self.push_overflow(mailbox, ready_mask, bit)
    }

    fn push_overflow(
        &self,
        mailbox: SharedMailbox,
        ready_mask: &AtomicU32,
        bit: u32,
    ) -> (bool, bool) {
        locks::spin_lock(&self.lock, None);
        let queue = unsafe { &mut *self.queue.get() };
        queue.push_back(mailbox);
        let qlen = queue.len();
        self.queue_len.store(qlen, Ordering::SeqCst);
        let total = qlen
            + usize::from(!self.fast_slot.load(Ordering::Relaxed).is_null())
            + usize::from(!self.lifo_slot.load(Ordering::Relaxed).is_null());
        if total >= self.steal_threshold {
            Self::publish_ready(ready_mask, bit);
        }
        let congested = total >= self.steal_threshold.max(WAKE_PEER_THRESHOLD);
        self.lock.store(false, Ordering::Release);
        (total == 1, congested)
    }

    fn pop(&self, ready_mask: &AtomicU32, bit: u32) -> Option<SharedMailbox> {
        loop {
            let has_fifo = !self.fast_slot.load(Ordering::Relaxed).is_null()
                || self.queue_len.load(Ordering::Relaxed) > 0;
            let streak = unsafe { *self.lifo_streak.get() };
            if (!has_fifo || streak < MAX_LIFO_STREAK)
                && !self.lifo_slot.load(Ordering::Relaxed).is_null()
            {
                let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::Acquire);
                if !raw.is_null() {
                    if self.urgent.load(Ordering::Relaxed) {
                        self.urgent.store(false, Ordering::Relaxed);
                    }
                    unsafe {
                        *self.lifo_streak.get() = if has_fifo { streak + 1 } else { 0 };
                    }
                    // Defer clearing `ready_mask` until `pop` actually observes
                    // an empty queue below, avoiding global `ready_mask` RMW
                    // bouncing and 7 SeqCst barriers on every 0 <-> 1 pop.
                    return Some(SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    });
                }
            }
            if !self.fast_slot.load(Ordering::Relaxed).is_null() {
                let raw = self.fast_slot.swap(std::ptr::null_mut(), Ordering::Acquire);
                if !raw.is_null() {
                    if self.urgent.load(Ordering::Relaxed) {
                        self.urgent.store(false, Ordering::Relaxed);
                    }
                    unsafe {
                        *self.lifo_streak.get() = 0;
                    }
                    return Some(SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    });
                }
            }
            if self.queue_len.load(Ordering::Acquire) > 0 {
                locks::spin_lock(&self.lock, None);
                let queue = unsafe { &mut *self.queue.get() };
                let item = queue.pop_front();
                let qlen = queue.len();
                self.queue_len.store(qlen, Ordering::Release);
                self.lock.store(false, Ordering::Release);
                if item.is_some() {
                    unsafe {
                        *self.lifo_streak.get() = 0;
                    }
                    return item;
                }
            }
            if (ready_mask.load(Ordering::Relaxed) & bit) != 0 {
                if !self.clear_ready_if_empty(ready_mask, bit) {
                    continue;
                }
            } else if !self.is_empty() {
                continue;
            }
            return None;
        }
    }

    fn push_batch(&self, items: &mut [Option<SharedMailbox>], ready_mask: &AtomicU32, bit: u32) {
        let mut iter = items.iter_mut().filter_map(Option::take).peekable();
        if iter.peek().is_none() {
            return;
        }
        if self.queue_len.load(Ordering::Relaxed) == 0 {
            if let Some(first) = iter.next() {
                let raw = Arc::into_raw(first.inner) as *mut SharedMailboxInner;
                if self
                    .fast_slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        raw,
                        Ordering::SeqCst,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    if iter.peek().is_none() {
                        return;
                    }
                } else {
                    let first = SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    };
                    locks::spin_lock(&self.lock, None);
                    let queue = unsafe { &mut *self.queue.get() };
                    queue.push_back(first);
                    for mailbox in iter {
                        queue.push_back(mailbox);
                    }
                    let qlen = queue.len();
                    self.queue_len.store(qlen, Ordering::SeqCst);
                    if qlen + 1 >= self.steal_threshold {
                        Self::publish_ready(ready_mask, bit);
                    }
                    self.lock.store(false, Ordering::Release);
                    return;
                }
            }
        }
        locks::spin_lock(&self.lock, None);
        let queue = unsafe { &mut *self.queue.get() };
        for mailbox in iter {
            queue.push_back(mailbox);
        }
        let qlen = queue.len();
        self.queue_len.store(qlen, Ordering::SeqCst);
        if qlen + usize::from(!self.fast_slot.load(Ordering::Relaxed).is_null())
            >= self.steal_threshold
        {
            Self::publish_ready(ready_mask, bit);
        }
        self.lock.store(false, Ordering::Release);
    }

    fn try_steal_batch(
        &self,
        out: &mut [Option<SharedMailbox>; MAX_STEAL_BATCH],
        ready_mask: &AtomicU32,
        bit: u32,
    ) -> usize {
        let total = self.len(Ordering::Acquire);
        let active = self.active.load(Ordering::Acquire);
        let urgent = self.urgent.load(Ordering::Acquire);
        // Only steal when the victim has genuine queued backlog,
        // unless an urgent request wakeup is waiting behind an active
        // worker. Stealing at `total == 2` under multi-producer round-robin
        // causes idle workers to continually poach sticky actors from busy
        // peers, thrashing `exec_lock`/mailbox cache lines.
        if total < self.steal_threshold && !(urgent && active > 0 && total > 0) {
            return 0;
        }
        let mut stolen = 0;
        // Always steal `fast_slot` first (lock-free, oldest waiting actor).
        if !self.fast_slot.load(Ordering::Acquire).is_null() {
            let raw = self.fast_slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                out[0] = Some(SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                });
                stolen = 1;
            }
        }
        // If an urgent request was placed in `lifo_slot` while the victim is
        // busy, steal it so latency-sensitive requests don't wait behind a
        // long burst.
        if stolen == 0 && urgent && !self.lifo_slot.load(Ordering::Acquire).is_null() {
            let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                self.urgent.store(false, Ordering::Relaxed);
                out[0] = Some(SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                });
                stolen = 1;
            }
        }
        // If the victim still has a congested overflow queue, batch-steal up to
        // half of the remaining stealable work (capped at MAX_STEAL_BATCH) in
        // one non-blocking try_lock acquisition.
        let qlen_hint = self.queue_len.load(Ordering::Acquire);
        let want_more = if stolen == 0 {
            qlen_hint > 0
        } else {
            let remaining_stealable = if active > 0 {
                qlen_hint
            } else {
                qlen_hint.saturating_sub(1)
            };
            remaining_stealable >= 2
        };
        if want_more
            && self
                .lock
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
        {
            let queue = unsafe { &mut *self.queue.get() };
            let has_fast = !self.fast_slot.load(Ordering::Relaxed).is_null();
            let has_lifo = !self.lifo_slot.load(Ordering::Relaxed).is_null();
            let cur_total = usize::from(has_lifo) + usize::from(has_fast) + queue.len();
            let stealable = if self.active.load(Ordering::Relaxed) > 0 {
                cur_total
            } else {
                cur_total.saturating_sub(1)
            };
            let target = if stealable > 0 {
                (stealable / 2)
                    .clamp(usize::from(stolen == 0), MAX_STEAL_BATCH - stolen)
                    .min(queue.len())
            } else {
                0
            };
            for slot in out.iter_mut().skip(stolen).take(target) {
                if let Some(item) = queue.pop_front() {
                    *slot = Some(item);
                    stolen += 1;
                } else {
                    break;
                }
            }
            let qlen = queue.len();
            self.queue_len.store(qlen, Ordering::Release);
            self.lock.store(false, Ordering::Release);
        }
        if stolen == 0
            && self.len(Ordering::Acquire) >= 2
            && !self.lifo_slot.load(Ordering::Acquire).is_null()
        {
            let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::Acquire);
            if !raw.is_null() {
                out[0] = Some(SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                });
                stolen = 1;
            }
        }
        if stolen > 0 && self.is_empty() {
            self.clear_ready_if_empty(ready_mask, bit);
        }
        stolen
    }

    fn load(&self) -> usize {
        self.len(Ordering::Relaxed) + self.active.load(Ordering::Relaxed) as usize
    }

    fn remove_slot(
        &self,
        slot: usize,
        ready_mask: &AtomicU32,
        bit: u32,
    ) -> (Option<SharedMailbox>, bool) {
        let mut requeued = false;
        if !self.lifo_slot.load(Ordering::Acquire).is_null() {
            let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                let mailbox = SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                };
                if mailbox.inner.slot as usize == slot {
                    if self.is_empty() {
                        self.clear_ready_if_empty(ready_mask, bit);
                    }
                    return (Some(mailbox), false);
                }
                let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
                if self
                    .lifo_slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        raw,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_err()
                {
                    let mailbox = SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    };
                    let _ = self.push(mailbox, ready_mask, bit);
                } else {
                    Self::publish_ready(ready_mask, bit);
                }
                requeued = true;
            }
        }
        if !self.fast_slot.load(Ordering::Acquire).is_null() {
            let raw = self.fast_slot.swap(std::ptr::null_mut(), Ordering::AcqRel);
            if !raw.is_null() {
                let mailbox = SharedMailbox {
                    inner: unsafe { Arc::from_raw(raw) },
                };
                if mailbox.inner.slot as usize == slot {
                    if self.is_empty() {
                        self.clear_ready_if_empty(ready_mask, bit);
                    }
                    return (Some(mailbox), requeued);
                }
                let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
                if self
                    .fast_slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        raw,
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                    )
                    .is_err()
                {
                    let mailbox = SharedMailbox {
                        inner: unsafe { Arc::from_raw(raw) },
                    };
                    locks::spin_lock(&self.lock, None);
                    let queue = unsafe { &mut *self.queue.get() };
                    queue.push_front(mailbox);
                    self.queue_len.store(queue.len(), Ordering::Release);
                    self.lock.store(false, Ordering::Release);
                }
                Self::publish_ready(ready_mask, bit);
                requeued = true;
            }
        }
        locks::spin_lock(&self.lock, None);
        let queue = unsafe { &mut *self.queue.get() };
        let removed = queue.remove_slot(slot);
        let qlen = queue.len();
        self.queue_len.store(qlen, Ordering::Release);
        self.lock.store(false, Ordering::Release);
        if qlen == 0 && self.is_empty() {
            self.clear_ready_if_empty(ready_mask, bit);
        }
        (removed, requeued)
    }
}
