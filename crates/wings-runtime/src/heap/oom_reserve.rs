//! Pre-committed BSS emergency worklist reserve for OOM-safe GC.
//!
//! When a heap with `capacity > INLINE_WORKLIST_CAP` triggers GC under native
//! OOM and `allocate_array(cap, 0u16)` returns `Err`, GC borrows one of these
//! statically committed `[u16; MAX_RECORDS]` buffers instead of aborting the
//! collection with `reclaimed = 0`. Zero heap allocation is needed to acquire
//! or release a slot.

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU8, Ordering};

use super::MAX_RECORDS;

const RESERVE_SLOTS: usize = 4;

struct ReserveSlot {
    in_use: AtomicU8,
    buffer: UnsafeCell<[u16; MAX_RECORDS]>,
}

// SAFETY: `buffer` is accessed exclusively by the holder that transitioned
// `in_use` from `0` to `1` with `Acquire` ordering and releases it on `Drop`.
unsafe impl Sync for ReserveSlot {}

impl ReserveSlot {
    const fn new() -> Self {
        Self {
            in_use: AtomicU8::new(0),
            buffer: UnsafeCell::new([0; MAX_RECORDS]),
        }
    }
}

static EMERGENCY_WORKLISTS: [ReserveSlot; RESERVE_SLOTS] = [
    ReserveSlot::new(),
    ReserveSlot::new(),
    ReserveSlot::new(),
    ReserveSlot::new(),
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
    pub(super) fn as_mut_ptr(&mut self) -> *mut u16 {
        EMERGENCY_WORKLISTS[usize::from(self.slot)]
            .buffer
            .get()
            .cast::<u16>()
    }
}

impl Drop for EmergencyWorklistGuard {
    fn drop(&mut self) {
        EMERGENCY_WORKLISTS[usize::from(self.slot)]
            .in_use
            .store(0, Ordering::Release);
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
    }
}
