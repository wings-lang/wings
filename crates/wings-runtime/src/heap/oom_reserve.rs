//! Pre-committed BSS emergency worklist & mark-bitmap reserve for OOM-safe GC,
//! plus tiered `MarkBits` keeping small heaps (<= 1,024 slots) stack-inline
//! while spilling larger heaps to the pre-accounted Rust heap or BSS reserve
//! so the coroutine stack frame never grows with `MAX_RECORDS`.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU8, Ordering};

use super::{MAX_RECORDS, allocate_array};

pub(super) const INLINE_MARK_SLOTS: usize = 1024;
pub(super) const INLINE_MARK_WORDS: usize = INLINE_MARK_SLOTS / 64;
const MAX_MARK_WORDS: usize = MAX_RECORDS.div_ceil(64);
pub(super) const EMERGENCY_WORKLIST_CAP: usize = 1024;
const RESERVE_SLOTS: usize = 4;

struct WorklistReserveSlot {
    in_use: AtomicU8,
    buffer: UnsafeCell<[u32; EMERGENCY_WORKLIST_CAP]>,
}

// SAFETY: `buffer` is accessed exclusively by the holder that transitioned
// `in_use` from `0` to `1` with `Acquire` ordering and releases it on `Drop`.
unsafe impl Sync for WorklistReserveSlot {}

impl WorklistReserveSlot {
    const fn new() -> Self {
        Self {
            in_use: AtomicU8::new(0),
            buffer: UnsafeCell::new([0; EMERGENCY_WORKLIST_CAP]),
        }
    }
}

static EMERGENCY_WORKLISTS: [WorklistReserveSlot; RESERVE_SLOTS] = [
    WorklistReserveSlot::new(),
    WorklistReserveSlot::new(),
    WorklistReserveSlot::new(),
    WorklistReserveSlot::new(),
];

pub(super) struct EmergencyWorklistGuard {
    slot: u8,
}

impl EmergencyWorklistGuard {
    /// Attempts to borrow a pre-committed BSS worklist slot without allocating.
    #[cold]
    pub(super) fn try_acquire() -> Option<Self> {
        for (index, slot) in EMERGENCY_WORKLISTS.iter().enumerate() {
            if slot
                .in_use
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Some(Self { slot: index as u8 });
            }
        }
        None
    }

    #[inline]
    pub(super) fn as_mut_ptr(&mut self) -> *mut u32 {
        EMERGENCY_WORKLISTS[usize::from(self.slot)]
            .buffer
            .get()
            .cast::<u32>()
    }
}

impl Drop for EmergencyWorklistGuard {
    fn drop(&mut self) {
        EMERGENCY_WORKLISTS[usize::from(self.slot)]
            .in_use
            .store(0, Ordering::Release);
    }
}

struct MarkBitsReserveSlot {
    in_use: AtomicU8,
    words: UnsafeCell<[u64; MAX_MARK_WORDS]>,
}

// SAFETY: `words` is accessed exclusively by the holder that transitioned
// `in_use` from `0` to `1` with `Acquire` ordering and releases it on `Drop`.
unsafe impl Sync for MarkBitsReserveSlot {}

impl MarkBitsReserveSlot {
    const fn new() -> Self {
        Self {
            in_use: AtomicU8::new(0),
            words: UnsafeCell::new([0; MAX_MARK_WORDS]),
        }
    }
}

static EMERGENCY_MARK_BITS: [MarkBitsReserveSlot; RESERVE_SLOTS] = [
    MarkBitsReserveSlot::new(),
    MarkBitsReserveSlot::new(),
    MarkBitsReserveSlot::new(),
    MarkBitsReserveSlot::new(),
];

pub(super) struct EmergencyMarkBitsGuard {
    slot: u8,
    words: u16,
}

impl EmergencyMarkBitsGuard {
    #[cold]
    pub(super) fn try_acquire(word_count: usize) -> Option<Self> {
        debug_assert!(word_count <= MAX_MARK_WORDS);
        for (index, slot) in EMERGENCY_MARK_BITS.iter().enumerate() {
            if slot
                .in_use
                .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                // SAFETY: Exclusive ownership acquired via `in_use` CAS above and
                // `word_count <= MAX_MARK_WORDS`.
                let slice = unsafe {
                    std::slice::from_raw_parts_mut(slot.words.get().cast::<u64>(), word_count)
                };
                slice.fill(0);
                return Some(Self {
                    slot: index as u8,
                    words: word_count as u16,
                });
            }
        }
        None
    }

    #[inline]
    fn as_slice(&self) -> &[u64] {
        // SAFETY: Holder exclusively owns this reserve slot until `Drop` and
        // `self.words <= MAX_MARK_WORDS`.
        unsafe {
            std::slice::from_raw_parts(
                EMERGENCY_MARK_BITS[usize::from(self.slot)]
                    .words
                    .get()
                    .cast::<u64>(),
                usize::from(self.words),
            )
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [u64] {
        // SAFETY: Holder exclusively owns this reserve slot until `Drop` and
        // `self.words <= MAX_MARK_WORDS`.
        unsafe {
            std::slice::from_raw_parts_mut(
                EMERGENCY_MARK_BITS[usize::from(self.slot)]
                    .words
                    .get()
                    .cast::<u64>(),
                usize::from(self.words),
            )
        }
    }
}

impl Drop for EmergencyMarkBitsGuard {
    fn drop(&mut self) {
        EMERGENCY_MARK_BITS[usize::from(self.slot)]
            .in_use
            .store(0, Ordering::Release);
    }
}

pub(super) enum MarkBits {
    Inline([u64; INLINE_MARK_WORDS]),
    Heap(Box<[u64]>),
    Emergency(EmergencyMarkBitsGuard),
    Unavailable,
}

impl MarkBits {
    pub(super) fn new(capacity: usize) -> Self {
        if capacity <= INLINE_MARK_SLOTS {
            return Self::Inline([0; INLINE_MARK_WORDS]);
        }
        let words = capacity.div_ceil(64);
        match allocate_array(words, 0u64) {
            Ok(boxed) => Self::Heap(boxed),
            Err(_) => match EmergencyMarkBitsGuard::try_acquire(words) {
                Some(guard) => Self::Emergency(guard),
                None => Self::Unavailable,
            },
        }
    }

    #[inline]
    pub(super) fn is_unavailable(&self) -> bool {
        matches!(self, Self::Unavailable)
    }

    #[inline]
    pub(super) fn as_slice(&self) -> &[u64] {
        match self {
            Self::Inline(words) => words,
            Self::Heap(words) => words,
            Self::Emergency(guard) => guard.as_slice(),
            Self::Unavailable => &[],
        }
    }

    #[inline]
    pub(super) fn as_mut_slice(&mut self) -> &mut [u64] {
        match self {
            Self::Inline(words) => words,
            Self::Heap(words) => words,
            Self::Emergency(guard) => guard.as_mut_slice(),
            Self::Unavailable => &mut [],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_slots_are_bounded_exclusive_and_reusable() {
        let mut guards = Vec::new();
        for _ in 0..RESERVE_SLOTS {
            let mut g = EmergencyWorklistGuard::try_acquire().expect("slot available");
            assert!(!g.as_mut_ptr().is_null());
            guards.push(g);
        }
        assert!(EmergencyWorklistGuard::try_acquire().is_none());
        guards.pop();
        let reacquired = EmergencyWorklistGuard::try_acquire();
        assert!(reacquired.is_some());
        drop(reacquired);
        drop(guards);

        let mut bit_guards = Vec::new();
        for _ in 0..RESERVE_SLOTS {
            let mut g = EmergencyMarkBitsGuard::try_acquire(MAX_MARK_WORDS).expect("mark slot");
            assert_eq!(g.as_slice().len(), MAX_MARK_WORDS);
            assert!(g.as_slice().iter().all(|&w| w == 0));
            g.as_mut_slice()[MAX_MARK_WORDS - 1] = u64::MAX;
            bit_guards.push(g);
        }
        assert!(EmergencyMarkBitsGuard::try_acquire(MAX_MARK_WORDS).is_none());
        drop(bit_guards);
        let fresh = EmergencyMarkBitsGuard::try_acquire(MAX_MARK_WORDS).expect("reacquired");
        assert_eq!(fresh.as_slice()[MAX_MARK_WORDS - 1], 0);
    }
}
