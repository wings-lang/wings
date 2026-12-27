mod intrusive;
mod queues;
mod rejections;
mod wake;

use intrusive::IntrusiveReadyQueue;
pub(super) use queues::RunQueues;
use rejections::RejectionCounters;
pub(super) use wake::{WakeSignal, WorkerWakeHub};

use super::*;
use std::sync::OnceLock;
use std::sync::atomic::AtomicPtr;
use std::thread::Thread;

pub(super) const WAKE_GLOBAL_BIT: u32 = 1 << 31;
const MAX_STEAL_BATCH: usize = 16;
const MAX_PRIORITY_STREAK: u8 = 3;
const WAKE_PEER_THRESHOLD: usize = 20;
pub(in crate::scheduler) const WARM_MAILBOX_CAPACITY: usize = 1024;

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
    request_slot: AtomicPtr<SharedMailboxInner>,
    priority_streak: UnsafeCell<u8>,
    previous_slow: AtomicBool,
    completed_messages: CachePadded<AtomicU64>,
    failed_messages: AtomicU64,
    pub(super) steal_threshold: usize,
    warm_mailboxes: Box<[AtomicU64]>,
}

// Safety: `request_slot`, `lifo_slot` and `fast_slot` own `Arc::into_raw` pointers exchanged
// atomically; `priority_streak` is accessed solely by the owning worker in `pop`;
// `queue` is only accessed while `lock` is held with Acquire/Release ordering.
unsafe impl Send for WorkerRunQueue {}
unsafe impl Sync for WorkerRunQueue {}

impl Drop for WorkerRunQueue {
    fn drop(&mut self) {
        for raw in [
            *self.request_slot.get_mut(),
            *self.lifo_slot.get_mut(),
            *self.fast_slot.get_mut(),
        ] {
            if !raw.is_null() {
                unsafe { drop(Arc::from_raw(raw)) };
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
            request_slot: AtomicPtr::new(std::ptr::null_mut()),
            priority_streak: UnsafeCell::new(0),
            previous_slow: AtomicBool::new(false),
            completed_messages: CachePadded(AtomicU64::new(0)),
            failed_messages: AtomicU64::new(0),
            steal_threshold,
            warm_mailboxes: (0..WARM_MAILBOX_CAPACITY)
                .map(|_| AtomicU64::new(0))
                .collect(),
        }
    }

    #[inline]
    fn len(&self, ordering: Ordering) -> usize {
        self.ordinary_len(ordering) + usize::from(!self.request_slot.load(ordering).is_null())
    }

    #[inline]
    fn ordinary_len(&self, ordering: Ordering) -> usize {
        usize::from(!self.lifo_slot.load(ordering).is_null())
            + usize::from(!self.fast_slot.load(ordering).is_null())
            + self.queue_len.load(ordering)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.lifo_slot.load(Ordering::Acquire).is_null()
            && self.fast_slot.load(Ordering::Acquire).is_null()
            && self.queue_len.load(Ordering::Acquire) == 0
            && !self.is_urgent()
    }

    #[inline]
    fn is_empty_seqcst(&self) -> bool {
        self.lifo_slot.load(Ordering::SeqCst).is_null()
            && self.fast_slot.load(Ordering::SeqCst).is_null()
            && self.queue_len.load(Ordering::SeqCst) == 0
            && self.request_slot.load(Ordering::SeqCst).is_null()
    }

    #[inline]
    fn is_urgent(&self) -> bool {
        !self.request_slot.load(Ordering::Acquire).is_null()
    }

    fn steal_priority(&self) -> usize {
        if self.is_urgent() {
            usize::MAX
        } else {
            self.ordinary_len(Ordering::Relaxed)
        }
    }

    fn take_request(&self) -> Option<SharedMailbox> {
        if !self.is_urgent() {
            return None;
        }
        let raw = self
            .request_slot
            .swap(std::ptr::null_mut(), Ordering::Acquire);
        (!raw.is_null()).then(|| SharedMailbox {
            inner: unsafe { Arc::from_raw(raw) },
        })
    }

    /// Dekker-safe bit clear: `fetch_and(SeqCst)` + `is_empty_seqcst()`
    /// pairs with `publish_ready`'s `fence(SeqCst)` so a racing producer on
    /// weakly ordered architectures (ARM64) cannot observe a stale `1` bit
    /// while this consumer observes an empty queue.
    #[inline]
    fn clear_ready_if_empty(&self, ready_mask: &AtomicU32, bit: u32) -> bool {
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

    fn try_push_request(&self, mailbox: SharedMailbox) -> Result<(), SharedMailbox> {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        self.request_slot
            .compare_exchange(
                std::ptr::null_mut(),
                raw,
                Ordering::SeqCst,
                Ordering::Relaxed,
            )
            .map(|_| ())
            .map_err(|_| SharedMailbox {
                inner: unsafe { Arc::from_raw(raw) },
            })
    }

    fn push_lifo(&self, mailbox: SharedMailbox, ready_mask: &AtomicU32, bit: u32) -> (bool, bool) {
        let raw = Arc::into_raw(mailbox.inner) as *mut SharedMailboxInner;
        let prev = self.lifo_slot.swap(raw, Ordering::SeqCst);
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

    fn pop(&self, queues: &RunQueues, bit: u32) -> Option<SharedMailbox> {
        let ready_mask = &queues.ready_mask;
        loop {
            let has_fifo = !self.fast_slot.load(Ordering::Relaxed).is_null()
                || self.queue_len.load(Ordering::Relaxed) > 0;
            let has_lifo = !self.lifo_slot.load(Ordering::Relaxed).is_null();
            let streak = unsafe { *self.priority_streak.get() };
            let allow_priority = !has_fifo || streak < MAX_PRIORITY_STREAK;
            if allow_priority
                && (streak == 0 || !has_lifo)
                && let Some(mailbox) = self.take_request()
            {
                unsafe {
                    *self.priority_streak.get() = if has_fifo || has_lifo { streak + 1 } else { 0 }
                };
                return Some(mailbox);
            }
            if has_fifo
                && streak == 0
                && !has_lifo
                && let Some(request) = queues.help_request(bit)
            {
                unsafe { *self.priority_streak.get() = 1 };
                return Some(request);
            }
            if allow_priority && has_lifo {
                let raw = self.lifo_slot.swap(std::ptr::null_mut(), Ordering::Acquire);
                if !raw.is_null() {
                    unsafe {
                        *self.priority_streak.get() = if has_fifo { streak + 1 } else { 0 };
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
                    unsafe {
                        *self.priority_streak.get() = 0;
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
                        *self.priority_streak.get() = 0;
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
        if self.queue_len.load(Ordering::Relaxed) == 0
            && let Some(first) = iter.next()
        {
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
        if let Some(request) = self.take_request() {
            out[0] = Some(request);
            if self.is_empty() {
                self.clear_ready_if_empty(ready_mask, bit);
            }
            return 1;
        }
        if self.ordinary_len(Ordering::Acquire) < self.steal_threshold {
            return 0;
        }
        self.take_ordinary_batch(out, ready_mask, bit)
    }

    fn take_ordinary_batch(
        &self,
        out: &mut [Option<SharedMailbox>; MAX_STEAL_BATCH],
        ready_mask: &AtomicU32,
        bit: u32,
    ) -> usize {
        let active = self.active.load(Ordering::Acquire);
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
        for priority in [&self.request_slot, &*self.lifo_slot] {
            if priority.load(Ordering::Acquire).is_null() {
                continue;
            }
            let raw = priority.swap(std::ptr::null_mut(), Ordering::AcqRel);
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
                if priority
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

#[cfg(test)]
mod tests;
