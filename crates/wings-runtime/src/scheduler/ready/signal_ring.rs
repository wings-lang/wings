#![allow(dead_code)]
//! Lock-free single-word MPSC signal ring buffer (zero heap allocation).
//!
//! Packs `head` (consumer index, low 16 bits) and `tail` (producer reservation
//! index, high 16 bits) into one `AtomicU32`, with per-slot sequence/ready
//! stamps so concurrent producers can reserve slots with a single CAS and
//! publish values without locking.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, Ordering};

pub(in crate::scheduler) const SIGNAL_RING_CAPACITY: usize = 64;
const MASK: usize = SIGNAL_RING_CAPACITY - 1;
const _: () = assert!(SIGNAL_RING_CAPACITY.is_power_of_two());
const _: () = assert!(SIGNAL_RING_CAPACITY <= u16::MAX as usize);

/// Fixed-capacity lock-free MPSC ring buffer for lightweight scheduler signals.
pub(in crate::scheduler) struct SignalRing {
    /// Low 16 bits: `head` (consumer read cursor).
    /// High 16 bits: `tail` (producer write cursor).
    cursors: AtomicU32,
    /// Per-slot publication tag: `0` = empty, non-zero = `signal | READY_BIT`.
    slots: [AtomicU32; SIGNAL_RING_CAPACITY],
    /// Optional payload word per slot (unused when `u32` signal suffices).
    _marker: UnsafeCell<()>,
}

const READY_BIT: u32 = 1 << 31;
const PAYLOAD_MASK: u32 = !READY_BIT;

// SAFETY: Producers coordinate via atomic CAS on `cursors` and release-store
// into their exclusively claimed slot; the single consumer reads with acquire
// ordering and clears the slot before advancing `head`.
unsafe impl Send for SignalRing {}
unsafe impl Sync for SignalRing {}

impl SignalRing {
    pub(in crate::scheduler) const fn new() -> Self {
        Self {
            cursors: AtomicU32::new(0),
            slots: [const { AtomicU32::new(0) }; SIGNAL_RING_CAPACITY],
            _marker: UnsafeCell::new(()),
        }
    }

    #[inline]
    fn unpack(packed: u32) -> (u16, u16) {
        (packed as u16, (packed >> 16) as u16)
    }

    #[inline]
    fn pack(head: u16, tail: u16) -> u32 {
        u32::from(head) | (u32::from(tail) << 16)
    }

    /// Enqueues a 31-bit signal value without blocking. Returns `false` if the
    /// ring is currently full.
    #[inline]
    pub(in crate::scheduler) fn try_push(&self, signal: u32) -> bool {
        let encoded = (signal & PAYLOAD_MASK) | READY_BIT;
        let mut cur = self.cursors.load(Ordering::Relaxed);
        loop {
            let (head, tail) = Self::unpack(cur);
            if tail.wrapping_sub(head) as usize >= SIGNAL_RING_CAPACITY {
                return false;
            }
            let next_tail = tail.wrapping_add(1);
            let next = Self::pack(head, next_tail);
            match self
                .cursors
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => {
                    let idx = usize::from(tail) & MASK;
                    self.slots[idx].store(encoded, Ordering::Release);
                    return true;
                }
                Err(actual) => cur = actual,
            }
        }
    }

    /// Pops the next published signal (single-consumer). Returns `None` if
    /// empty or if the oldest reserved producer has not yet published its slot.
    #[inline]
    pub(in crate::scheduler) fn try_pop(&self) -> Option<u32> {
        let cur = self.cursors.load(Ordering::Acquire);
        let (head, tail) = Self::unpack(cur);
        if head == tail {
            return None;
        }
        let idx = usize::from(head) & MASK;
        let raw = self.slots[idx].load(Ordering::Acquire);
        if (raw & READY_BIT) == 0 {
            return None;
        }
        self.slots[idx].store(0, Ordering::Release);
        // Advance `head` (low 16 bits) atomically without disturbing `tail`.
        let mut packed = cur;
        loop {
            let (h, t) = Self::unpack(packed);
            debug_assert_eq!(h, head);
            let next = Self::pack(h.wrapping_add(1), t);
            match self.cursors.compare_exchange_weak(
                packed,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(raw & PAYLOAD_MASK),
                Err(actual) => packed = actual,
            }
        }
    }

    #[inline]
    pub(in crate::scheduler) fn is_empty(&self) -> bool {
        let (head, tail) = Self::unpack(self.cursors.load(Ordering::Acquire));
        head == tail
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn fifo_wraparound_and_backpressure() {
        let ring = SignalRing::new();
        assert!(ring.is_empty());
        assert_eq!(ring.try_pop(), None);

        for i in 0..SIGNAL_RING_CAPACITY as u32 {
            assert!(ring.try_push(i));
        }
        assert!(!ring.try_push(999));
        assert!(!ring.is_empty());

        for i in 0..SIGNAL_RING_CAPACITY as u32 {
            assert_eq!(ring.try_pop(), Some(i));
        }
        assert!(ring.is_empty());

        // Wrap-around across multiple cycles.
        for round in 0..4u32 {
            for i in 0..32u32 {
                assert!(ring.try_push(round * 100 + i));
            }
            for i in 0..32u32 {
                assert_eq!(ring.try_pop(), Some(round * 100 + i));
            }
        }
        assert!(ring.is_empty());
    }

    #[test]
    fn mpsc_concurrent_producers_deliver_all_signals() {
        let ring = Arc::new(SignalRing::new());
        let producers = 4u32;
        let per_producer = 512u32;
        let total = (producers * per_producer) as usize;

        let ring_consumer = Arc::clone(&ring);
        let consumer = std::thread::spawn(move || {
            let mut seen = Vec::with_capacity(total);
            while seen.len() < total {
                if let Some(v) = ring_consumer.try_pop() {
                    seen.push(v);
                } else {
                    std::thread::yield_now();
                }
            }
            seen
        });

        std::thread::scope(|scope| {
            for p in 0..producers {
                let ring = Arc::clone(&ring);
                scope.spawn(move || {
                    for i in 0..per_producer {
                        let val = p * 10_000 + i;
                        while !ring.try_push(val) {
                            std::thread::yield_now();
                        }
                    }
                });
            }
        });

        let mut seen = consumer.join().unwrap();
        seen.sort_unstable();
        assert_eq!(seen.len(), total);
        let mut expected = Vec::with_capacity(total);
        for p in 0..producers {
            for i in 0..per_producer {
                expected.push(p * 10_000 + i);
            }
        }
        expected.sort_unstable();
        assert_eq!(seen, expected);
        assert!(ring.is_empty());
    }
}
