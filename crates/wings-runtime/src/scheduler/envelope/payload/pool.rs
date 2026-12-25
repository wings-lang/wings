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
    #[cfg(feature = "transfer-probe")]
    pub(in crate::scheduler) counter: Option<&'static std::sync::atomic::AtomicU64>,
}

impl<T> Drop for Local<T> {
    fn drop(&mut self) {
        #[cfg(feature = "transfer-probe")]
        let dropped = self.entries.len() as u64;
        for ptr in self.entries.drain(..) {
            // Safety: entries are dead allocations created by `Box::new(T)`
            // and their destructors already ran before caching.
            unsafe { std::alloc::dealloc(ptr.cast(), Layout::new::<T>()) };
        }
        #[cfg(feature = "transfer-probe")]
        if let Some(counter) = self.counter {
            counter.fetch_sub(dropped, std::sync::atomic::Ordering::Relaxed);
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
            #[cfg(feature = "transfer-probe")]
            use std::sync::atomic::{AtomicU64, Ordering};

            const _: () = assert!(std::mem::size_of::<$ty>() > 0);

            #[cfg(feature = "transfer-probe")]
            static LOCAL_RETAINED: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static ALLOC_CALLS: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static LOCAL_HITS: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static GLOBAL_HITS: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static FRESH_ALLOCS: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static RECYCLE_CALLS: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static LOCAL_PUSHES: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static GLOBAL_PUSHES: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static OVERFLOW_DEALLOCS: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static CROSS_THREAD_RECYCLES: AtomicU64 = AtomicU64::new(0);
            #[cfg(feature = "transfer-probe")]
            static OWNERS: std::sync::OnceLock<Mutex<std::collections::HashMap<usize, u64>>> =
                std::sync::OnceLock::new();

            #[cfg(feature = "transfer-probe")]
            fn owners() -> &'static Mutex<std::collections::HashMap<usize, u64>> {
                OWNERS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
            }

            thread_local! {
                static LOCAL: RefCell<Local<$ty>> =
                    const {
                        RefCell::new(Local {
                            entries: Vec::new(),
                            #[cfg(feature = "transfer-probe")]
                            counter: Some(&LOCAL_RETAINED),
                        })
                    };
            }

            static GLOBAL: Mutex<Vec<usize>> = Mutex::new(Vec::new());

            pub(super) fn alloc(value: $ty) -> *mut $ty {
                #[cfg(feature = "transfer-probe")]
                ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
                let ptr = if let Some(ptr) = pop_local() {
                    #[cfg(feature = "transfer-probe")]
                    LOCAL_HITS.fetch_add(1, Ordering::Relaxed);
                    unsafe { ptr.write(value) };
                    ptr
                } else if let Some(ptr) = pop_global() {
                    #[cfg(feature = "transfer-probe")]
                    GLOBAL_HITS.fetch_add(1, Ordering::Relaxed);
                    unsafe { ptr.write(value) };
                    ptr
                } else {
                    #[cfg(feature = "transfer-probe")]
                    FRESH_ALLOCS.fetch_add(1, Ordering::Relaxed);
                    Box::into_raw(Box::new(value))
                };
                #[cfg(feature = "transfer-probe")]
                {
                    let mut map = owners().lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(ptr as usize, crate::scheduler::pool_probe::current_tid());
                }
                ptr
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
                #[cfg(feature = "transfer-probe")]
                {
                    RECYCLE_CALLS.fetch_add(1, Ordering::Relaxed);
                    let mut map = owners().lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(alloc_tid) = map.remove(&(ptr as usize))
                        && alloc_tid != crate::scheduler::pool_probe::current_tid()
                    {
                        CROSS_THREAD_RECYCLES.fetch_add(1, Ordering::Relaxed);
                    }
                }
                if push_local(ptr) {
                    #[cfg(feature = "transfer-probe")]
                    LOCAL_PUSHES.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if push_global(ptr) {
                    #[cfg(feature = "transfer-probe")]
                    GLOBAL_PUSHES.fetch_add(1, Ordering::Relaxed);
                    return;
                }
                #[cfg(feature = "transfer-probe")]
                OVERFLOW_DEALLOCS.fetch_add(1, Ordering::Relaxed);
                unsafe { std::alloc::dealloc(ptr.cast(), std::alloc::Layout::new::<$ty>()) };
            }

            fn pop_local() -> Option<*mut $ty> {
                LOCAL
                    .try_with(|cell| {
                        let popped = cell.borrow_mut().entries.pop();
                        #[cfg(feature = "transfer-probe")]
                        if popped.is_some() {
                            LOCAL_RETAINED.fetch_sub(1, Ordering::Relaxed);
                        }
                        popped
                    })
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
                        #[cfg(feature = "transfer-probe")]
                        LOCAL_RETAINED.fetch_add(1, Ordering::Relaxed);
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

            #[cfg(feature = "transfer-probe")]
            #[allow(dead_code)]
            pub(in crate::scheduler) fn probe_stats()
            -> crate::scheduler::pool_probe::PayloadPoolProbeStats {
                let global_retained =
                    GLOBAL.lock().unwrap_or_else(|err| err.into_inner()).len() as u64;
                crate::scheduler::pool_probe::PayloadPoolProbeStats {
                    name: stringify!($name),
                    entry_bytes: std::mem::size_of::<$ty>() as u64,
                    local_cap: LOCAL_CAP as u64,
                    global_cap: $global_cap as u64,
                    local_retained_entries: LOCAL_RETAINED.load(Ordering::Relaxed),
                    global_retained_entries: global_retained,
                    alloc_calls: ALLOC_CALLS.load(Ordering::Relaxed),
                    local_hits: LOCAL_HITS.load(Ordering::Relaxed),
                    global_hits: GLOBAL_HITS.load(Ordering::Relaxed),
                    fresh_allocs: FRESH_ALLOCS.load(Ordering::Relaxed),
                    recycle_calls: RECYCLE_CALLS.load(Ordering::Relaxed),
                    local_pushes: LOCAL_PUSHES.load(Ordering::Relaxed),
                    global_pushes: GLOBAL_PUSHES.load(Ordering::Relaxed),
                    overflow_deallocs: OVERFLOW_DEALLOCS.load(Ordering::Relaxed),
                    cross_thread_recycles: CROSS_THREAD_RECYCLES.load(Ordering::Relaxed),
                }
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
