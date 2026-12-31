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
pub(in crate::scheduler) const BATCH_TRANSFER: usize = 16;

/// Provenance-preserving sendable raw pointer for cross-thread pool transfers.
#[repr(transparent)]
pub(in crate::scheduler) struct SendPtr<T>(pub(in crate::scheduler) *mut T);

impl<T> Clone for SendPtr<T> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for SendPtr<T> {}

// SAFETY: `SendPtr<T>` only transfers uniquely owned dead allocations between pool threads.
unsafe impl<T> Send for SendPtr<T> {}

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
            use crate::scheduler::envelope::payload::pool::{
                BATCH_TRANSFER, LOCAL_CAP, Local, SendPtr,
            };
            use std::cell::RefCell;
            use std::sync::Mutex;
            #[cfg(feature = "transfer-probe")]
            use std::sync::atomic::{AtomicU64, Ordering};

            const _: () = assert!(std::mem::size_of::<$ty>() > 0);
            const TRANSFER_BATCH: usize = if $global_cap < BATCH_TRANSFER {
                if $global_cap == 0 { 1 } else { $global_cap }
            } else {
                BATCH_TRANSFER
            };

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

            static GLOBAL: Mutex<Vec<SendPtr<$ty>>> = Mutex::new(Vec::new());

            pub(super) fn alloc_uninit() -> *mut $ty {
                #[cfg(feature = "transfer-probe")]
                ALLOC_CALLS.fetch_add(1, Ordering::Relaxed);
                let ptr = if let Some(ptr) = pop_local() {
                    #[cfg(feature = "transfer-probe")]
                    LOCAL_HITS.fetch_add(1, Ordering::Relaxed);
                    ptr
                } else if let Some(ptr) = pop_global() {
                    #[cfg(feature = "transfer-probe")]
                    GLOBAL_HITS.fetch_add(1, Ordering::Relaxed);
                    ptr
                } else {
                    #[cfg(feature = "transfer-probe")]
                    FRESH_ALLOCS.fetch_add(1, Ordering::Relaxed);
                    Box::into_raw(Box::<std::mem::MaybeUninit<$ty>>::new_uninit()).cast::<$ty>()
                };
                #[cfg(feature = "transfer-probe")]
                {
                    let mut map = owners().lock().unwrap_or_else(|e| e.into_inner());
                    map.insert(ptr as usize, crate::scheduler::pool_probe::current_tid());
                }
                ptr
            }

            pub(super) fn alloc(value: $ty) -> *mut $ty {
                let ptr = alloc_uninit();
                // SAFETY: `ptr` is a uniquely owned, properly aligned uninitialized `$ty` slot.
                unsafe { ptr.write(value) };
                ptr
            }

            /// Drops the value in place and retains the allocation for reuse.
            ///
            /// # Safety
            /// `ptr` must be a live allocation returned by `alloc`.
            pub(super) unsafe fn recycle_drop(ptr: *mut $ty) {
                // SAFETY: Caller guarantees `ptr` is a live owned `$ty` allocation from `alloc`.
                unsafe {
                    std::ptr::drop_in_place(ptr);
                    recycle_raw(ptr);
                }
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
                flush_to_global(ptr);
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
                let mut extra = [SendPtr(std::ptr::null_mut::<$ty>()); TRANSFER_BATCH];
                let mut extra_len = 0usize;
                let first = {
                    let mut global = GLOBAL.lock().unwrap_or_else(|err| err.into_inner());
                    let first = global.pop()?;
                    let target = TRANSFER_BATCH.saturating_sub(1);
                    while extra_len < target {
                        let Some(raw) = global.pop() else {
                            break;
                        };
                        extra[extra_len] = raw;
                        extra_len += 1;
                    }
                    first.0
                };
                if extra_len > 0 {
                    let stored = LOCAL
                        .try_with(|cell| {
                            let mut local = cell.borrow_mut();
                            let room = LOCAL_CAP.saturating_sub(local.entries.len());
                            let take = extra_len.min(room);
                            for &SendPtr(raw) in &extra[..take] {
                                local.entries.push(raw);
                            }
                            #[cfg(feature = "transfer-probe")]
                            if take > 0 {
                                LOCAL_RETAINED.fetch_add(take as u64, Ordering::Relaxed);
                            }
                            take
                        })
                        .unwrap_or(0);
                    for &SendPtr(raw) in &extra[stored..extra_len] {
                        // SAFETY: `raw` is a dead non-zero-sized `$ty` allocation popped from `GLOBAL`.
                        unsafe {
                            std::alloc::dealloc(raw.cast(), std::alloc::Layout::new::<$ty>());
                        }
                    }
                }
                Some(first)
            }

            fn flush_to_global(ptr: *mut $ty) {
                let mut batch = [SendPtr(std::ptr::null_mut::<$ty>()); TRANSFER_BATCH];
                batch[0] = SendPtr(ptr);
                let mut count = 1usize;
                let drain_target = TRANSFER_BATCH.saturating_sub(1);
                if drain_target > 0 {
                    let _ = LOCAL.try_with(|cell| {
                        let mut local = cell.borrow_mut();
                        let take = drain_target.min(local.entries.len());
                        let split = local.entries.len() - take;
                        for entry in local.entries.drain(split..) {
                            batch[count] = SendPtr(entry);
                            count += 1;
                        }
                        #[cfg(feature = "transfer-probe")]
                        if take > 0 {
                            LOCAL_RETAINED.fetch_sub(take as u64, Ordering::Relaxed);
                        }
                    });
                }
                let pushed = {
                    let mut global = GLOBAL.lock().unwrap_or_else(|err| err.into_inner());
                    let room = ($global_cap as usize).saturating_sub(global.len());
                    let take = count.min(room);
                    global.extend_from_slice(&batch[..take]);
                    take
                };
                #[cfg(feature = "transfer-probe")]
                if pushed > 0 {
                    GLOBAL_PUSHES.fetch_add(pushed as u64, Ordering::Relaxed);
                }
                let overflow = count - pushed;
                if overflow > 0 {
                    #[cfg(feature = "transfer-probe")]
                    OVERFLOW_DEALLOCS.fetch_add(overflow as u64, Ordering::Relaxed);
                    for &SendPtr(raw) in &batch[pushed..count] {
                        // SAFETY: `raw` is a dead non-zero-sized `$ty` allocation excluded from `GLOBAL`.
                        unsafe {
                            std::alloc::dealloc(raw.cast(), std::alloc::Layout::new::<$ty>());
                        }
                    }
                }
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
        // SAFETY: `ptr` was just allocated by `local_pool::alloc` and is owned here.
        unsafe { local_pool::recycle_drop(ptr) };
        assert_eq!(DROPS_LOCAL.load(Ordering::Relaxed), 1);
        let reused = local_pool::alloc(TrackedLocal(1));
        assert_eq!(reused, ptr);
        assert_eq!(DROPS_LOCAL.load(Ordering::Relaxed), 1);
        // SAFETY: `reused` is a live allocation from `local_pool::alloc`.
        unsafe { local_pool::recycle_drop(reused) };
        assert_eq!(DROPS_LOCAL.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn recycle_raw_skips_the_moved_out_destructor() {
        let ptr = raw_pool::alloc(TrackedRaw(1));
        // SAFETY: `ptr` is a live allocation from `raw_pool::alloc`; moving out precedes `recycle_raw`.
        let value = unsafe {
            let value = ptr.read();
            raw_pool::recycle_raw(ptr);
            value
        };
        assert_eq!(value.0, 1);
        assert_eq!(DROPS_RAW.load(Ordering::Relaxed), 0);
        drop(value);
        assert_eq!(DROPS_RAW.load(Ordering::Relaxed), 1);
        let reused = raw_pool::alloc(TrackedRaw(1));
        assert_eq!(reused, ptr);
        // SAFETY: `reused` is a live allocation from `raw_pool::alloc`.
        unsafe { raw_pool::recycle_drop(reused) };
        assert_eq!(DROPS_RAW.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn overflows_the_local_cache_into_a_bounded_global_pool() {
        let payloads: Vec<SendPtr<TrackedCross>> = (0..LOCAL_CAP + 2)
            .map(|value| SendPtr(cross_pool::alloc(TrackedCross(value as u64))))
            .collect();
        let addresses: Vec<usize> = payloads.iter().map(|p| p.0 as usize).collect();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            for SendPtr(ptr) in payloads {
                // SAFETY: Each pointer came from `cross_pool::alloc` and is uniquely owned by `worker`.
                unsafe { cross_pool::recycle_drop(ptr) };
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
        // SAFETY: `first`, `second`, and `fresh` are live allocations from `cross_pool::alloc`.
        unsafe {
            cross_pool::recycle_drop(first);
            cross_pool::recycle_drop(second);
            cross_pool::recycle_drop(fresh);
        }
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        assert_eq!(DROPS_CROSS.load(Ordering::Relaxed), LOCAL_CAP + 5);
    }

    static DROPS_BATCH: AtomicUsize = AtomicUsize::new(0);
    #[allow(dead_code)]
    struct TrackedBatch(u64);
    impl Drop for TrackedBatch {
        fn drop(&mut self) {
            DROPS_BATCH.fetch_add(1, Ordering::Relaxed);
        }
    }
    payload_pool!(batch_pool, TrackedBatch, 32);

    #[test]
    fn cross_thread_pipeline_transfers_batches_and_bounds_global_overflow() {
        // Recycle exactly LOCAL_CAP + 32 so local holds 64 and global holds 32
        // (two full 16-entry batch flushes, zero OS deallocations yet).
        let total = LOCAL_CAP + 32;
        let ptrs: Vec<SendPtr<TrackedBatch>> = (0..total)
            .map(|i| SendPtr(batch_pool::alloc(TrackedBatch(i as u64))))
            .collect();
        let expected: std::collections::HashSet<usize> =
            ptrs.iter().map(|p| p.0 as usize).collect();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (exit_tx, exit_rx) = std::sync::mpsc::channel();
        let recycler = std::thread::spawn(move || {
            for SendPtr(ptr) in ptrs {
                // SAFETY: Each pointer came from `batch_pool::alloc` and is uniquely owned by `recycler`.
                unsafe { batch_pool::recycle_drop(ptr) };
            }
            done_tx.send(()).unwrap();
            exit_rx.recv().unwrap();
        });
        done_rx.recv().unwrap();
        assert_eq!(DROPS_BATCH.load(Ordering::Relaxed), total);

        // Allocator thread pulls all 32 global entries in two 16-entry batches,
        // reusing blocks from the recycler thread without double-dropping.
        let mut reused = Vec::new();
        for i in 0..32 {
            let p = batch_pool::alloc(TrackedBatch(i as u64));
            assert!(expected.contains(&(p as usize)));
            reused.push(p);
        }
        // Global pool is now drained and none of the 96 blocks have been freed
        // to the system allocator, so the next allocation must be fresh.
        let fresh = batch_pool::alloc(TrackedBatch(999));
        assert!(!expected.contains(&(fresh as usize)));
        for p in reused {
            // SAFETY: Each `p` is a live allocation returned by `batch_pool::alloc`.
            unsafe { batch_pool::recycle_drop(p) };
        }
        // SAFETY: `fresh` is a live allocation returned by `batch_pool::alloc`.
        unsafe { batch_pool::recycle_drop(fresh) };
        exit_tx.send(()).unwrap();
        recycler.join().unwrap();
        assert_eq!(DROPS_BATCH.load(Ordering::Relaxed), total + 33);
    }
}
