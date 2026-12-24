//! Bounded recycling pools for boxed envelope payloads.
//!
//! Envelopes are produced on the sender's worker and consumed on the
//! receiver's, so a purely thread-local cache would miss most cross-thread
//! traffic. Each payload type keeps a small per-thread cache and overflows
//! into a capped global pool; the hot path only locks the global pool when the
//! local cache is empty or full. Pooled blocks are dropped in place before
//! caching, so `Arc` handles and resource reservations are released
//! immediately and only the raw allocation is retained for reuse.

use std::alloc::Layout;

pub(in crate::scheduler) const LOCAL_CAP: usize = 64;

pub(in crate::scheduler) struct Local<T> {
    pub(in crate::scheduler) entries: Vec<*mut T>,
}

impl<T> Drop for Local<T> {
    fn drop(&mut self) {
        for ptr in self.entries.drain(..) {
            // Safety: entries are dead allocations created by `Box::new(T)`
            // and their destructors already ran before caching.
            unsafe { std::alloc::dealloc(ptr.cast(), Layout::new::<T>()) };
        }
    }
}

macro_rules! payload_pool {
    ($name:ident, $ty:ty, $global_cap:expr) => {
        pub(super) mod $name {
            use super::*;
            use crate::scheduler::envelope::payload::pool::{LOCAL_CAP, Local};
            use std::cell::RefCell;
            use std::sync::Mutex;

            const _: () = assert!(std::mem::size_of::<$ty>() > 0);

            thread_local! {
                static LOCAL: RefCell<Local<$ty>> =
                    const { RefCell::new(Local { entries: Vec::new() }) };
            }

            static GLOBAL: Mutex<Vec<usize>> = Mutex::new(Vec::new());

            pub(super) fn alloc(value: $ty) -> *mut $ty {
                if let Some(ptr) = pop_local().or_else(pop_global) {
                    // Safety: the cached block is a dead allocation of `$ty`
                    // whose destructor already ran.
                    unsafe { ptr.write(value) };
                    return ptr;
                }
                Box::into_raw(Box::new(value))
            }

            /// Drops the value in place and retains the allocation for reuse.
            ///
            /// # Safety
            /// `ptr` must be a live allocation returned by `alloc`.
            pub(super) unsafe fn recycle_drop(ptr: *mut $ty) {
                unsafe { std::ptr::drop_in_place(ptr) };
                unsafe { recycle_raw(ptr) };
            }

            /// Retains an allocation whose value was moved out.
            ///
            /// # Safety
            /// `ptr` must be an allocation returned by `alloc` and its value
            /// must already have been moved out or dropped.
            pub(super) unsafe fn recycle_raw(ptr: *mut $ty) {
                if push_local(ptr) {
                    return;
                }
                if push_global(ptr) {
                    return;
                }
                unsafe { std::alloc::dealloc(ptr.cast(), std::alloc::Layout::new::<$ty>()) };
            }

            fn pop_local() -> Option<*mut $ty> {
                LOCAL
                    .try_with(|cell| cell.borrow_mut().entries.pop())
                    .ok()
                    .flatten()
            }

            fn push_local(ptr: *mut $ty) -> bool {
                LOCAL
                    .try_with(|cell| {
                        let mut local = cell.borrow_mut();
                        if local.entries.len() >= LOCAL_CAP {
                            return false;
                        }
                        local.entries.push(ptr);
                        true
                    })
                    .unwrap_or(false)
            }

            fn pop_global() -> Option<*mut $ty> {
                let mut global = GLOBAL.lock().unwrap_or_else(|err| err.into_inner());
                global.pop().map(|raw| raw as *mut $ty)
            }

            fn push_global(ptr: *mut $ty) -> bool {
                let mut global = GLOBAL.lock().unwrap_or_else(|err| err.into_inner());
                if global.len() >= $global_cap {
                    return false;
                }
                global.push(ptr as usize);
                true
            }
        }
    };
}

pub(super) use payload_pool;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static DROPS_LOCAL: AtomicUsize = AtomicUsize::new(0);
    static DROPS_RAW: AtomicUsize = AtomicUsize::new(0);
    static DROPS_CROSS: AtomicUsize = AtomicUsize::new(0);

    #[allow(dead_code)]
    struct TrackedLocal(u64);
    #[allow(dead_code)]
    struct TrackedRaw(u64);
    #[allow(dead_code)]
    struct TrackedCross(u64);

    impl Drop for TrackedLocal {
        fn drop(&mut self) {
            DROPS_LOCAL.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Drop for TrackedRaw {
        fn drop(&mut self) {
            DROPS_RAW.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Drop for TrackedCross {
        fn drop(&mut self) {
            DROPS_CROSS.fetch_add(1, Ordering::Relaxed);
        }
    }

    payload_pool!(local_pool, TrackedLocal, 2);
    payload_pool!(raw_pool, TrackedRaw, 2);
    payload_pool!(cross_pool, TrackedCross, 2);

    #[test]
    fn recycles_within_a_thread_and_runs_the_destructor_once() {
        let ptr = local_pool::alloc(TrackedLocal(1));
        unsafe { local_pool::recycle_drop(ptr) };
        assert_eq!(DROPS_LOCAL.load(Ordering::Relaxed), 1);
        let reused = local_pool::alloc(TrackedLocal(1));
        assert_eq!(reused, ptr);
        assert_eq!(DROPS_LOCAL.load(Ordering::Relaxed), 1);
        unsafe { local_pool::recycle_drop(reused) };
        assert_eq!(DROPS_LOCAL.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn recycle_raw_skips_the_moved_out_destructor() {
        let ptr = raw_pool::alloc(TrackedRaw(1));
        let value = unsafe { ptr.read() };
        assert_eq!(value.0, 1);
        unsafe { raw_pool::recycle_raw(ptr) };
        assert_eq!(DROPS_RAW.load(Ordering::Relaxed), 0);
        drop(value);
        assert_eq!(DROPS_RAW.load(Ordering::Relaxed), 1);
        let reused = raw_pool::alloc(TrackedRaw(1));
        assert_eq!(reused, ptr);
        unsafe { raw_pool::recycle_drop(reused) };
        assert_eq!(DROPS_RAW.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn overflows_the_local_cache_into_a_bounded_global_pool() {
        let addresses: Vec<usize> = (0..LOCAL_CAP + 2)
            .map(|value| cross_pool::alloc(TrackedCross(value as u64)) as usize)
            .collect();
        let payloads = addresses.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            for ptr in payloads {
                unsafe { cross_pool::recycle_drop(ptr as *mut TrackedCross) };
            }
            ready_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        ready_rx.recv().unwrap();
        assert_eq!(DROPS_CROSS.load(Ordering::Relaxed), LOCAL_CAP + 2);
        // The worker keeps LOCAL_CAP blocks in its thread cache and pushes
        // the remaining two into the global pool.
        let first = cross_pool::alloc(TrackedCross(100));
        let second = cross_pool::alloc(TrackedCross(101));
        assert!(addresses.contains(&(first as usize)));
        assert!(addresses.contains(&(second as usize)));
        let fresh = cross_pool::alloc(TrackedCross(102));
        assert!(!addresses.contains(&(fresh as usize)));
        unsafe {
            cross_pool::recycle_drop(first);
            cross_pool::recycle_drop(second);
            cross_pool::recycle_drop(fresh);
        }
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(DROPS_CROSS.load(Ordering::Relaxed), LOCAL_CAP + 5);
    }
}
