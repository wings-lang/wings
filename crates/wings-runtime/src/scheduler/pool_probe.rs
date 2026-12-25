//! Transfer-probe counters for mailbox chunks and envelope payload pools.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

static NEXT_TID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static THIS_TID: u64 = NEXT_TID.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(in crate::scheduler) fn current_tid() -> u64 {
    THIS_TID.with(|id| *id)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MailboxChunkProbeStats {
    pub chunk_bytes: u64,
    pub acquire_attempts: u64,
    pub spare_hits: u64,
    pub alloc_new: u64,
    pub recycle_cached: u64,
    pub recycle_dropped: u64,
    pub release_spare: u64,
    pub free_total: u64,
    pub cross_thread_frees: u64,
    pub current_live_chunks: u64,
    pub current_spare_chunks: u64,
}

struct ChunkProbe {
    acquire_attempts: AtomicU64,
    spare_hits: AtomicU64,
    alloc_new: AtomicU64,
    recycle_cached: AtomicU64,
    recycle_dropped: AtomicU64,
    release_spare: AtomicU64,
    free_total: AtomicU64,
    cross_thread_frees: AtomicU64,
    current_live_chunks: AtomicU64,
    current_spare_chunks: AtomicU64,
}

static CHUNK_PROBE: ChunkProbe = ChunkProbe {
    acquire_attempts: AtomicU64::new(0),
    spare_hits: AtomicU64::new(0),
    alloc_new: AtomicU64::new(0),
    recycle_cached: AtomicU64::new(0),
    recycle_dropped: AtomicU64::new(0),
    release_spare: AtomicU64::new(0),
    free_total: AtomicU64::new(0),
    cross_thread_frees: AtomicU64::new(0),
    current_live_chunks: AtomicU64::new(0),
    current_spare_chunks: AtomicU64::new(0),
};

static CHUNK_OWNERS: OnceLock<Mutex<HashMap<usize, u64>>> = OnceLock::new();

fn chunk_owners() -> &'static Mutex<HashMap<usize, u64>> {
    CHUNK_OWNERS.get_or_init(|| Mutex::new(HashMap::new()))
}

#[inline]
pub(in crate::scheduler) fn record_chunk_acquire_attempt() {
    CHUNK_PROBE.acquire_attempts.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(in crate::scheduler) fn record_chunk_spare_hit() {
    CHUNK_PROBE.spare_hits.fetch_add(1, Ordering::Relaxed);
    CHUNK_PROBE
        .current_spare_chunks
        .fetch_sub(1, Ordering::Relaxed);
}

#[inline]
pub(in crate::scheduler) fn record_chunk_alloc(ptr: usize) {
    CHUNK_PROBE.alloc_new.fetch_add(1, Ordering::Relaxed);
    CHUNK_PROBE
        .current_live_chunks
        .fetch_add(1, Ordering::Relaxed);
    let mut map = chunk_owners().lock().unwrap_or_else(|e| e.into_inner());
    map.insert(ptr, current_tid());
}

#[inline]
pub(in crate::scheduler) fn record_chunk_recycle_cached() {
    CHUNK_PROBE.recycle_cached.fetch_add(1, Ordering::Relaxed);
    CHUNK_PROBE
        .current_spare_chunks
        .fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(in crate::scheduler) fn record_chunk_recycle_dropped() {
    CHUNK_PROBE.recycle_dropped.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(in crate::scheduler) fn record_chunk_release_spare() {
    CHUNK_PROBE.release_spare.fetch_add(1, Ordering::Relaxed);
    CHUNK_PROBE
        .current_spare_chunks
        .fetch_sub(1, Ordering::Relaxed);
}

#[inline]
pub(in crate::scheduler) fn record_chunk_free(ptr: usize) {
    CHUNK_PROBE.free_total.fetch_add(1, Ordering::Relaxed);
    CHUNK_PROBE
        .current_live_chunks
        .fetch_sub(1, Ordering::Relaxed);
    let mut map = chunk_owners().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(alloc_tid) = map.remove(&ptr)
        && alloc_tid != current_tid()
    {
        CHUNK_PROBE
            .cross_thread_frees
            .fetch_add(1, Ordering::Relaxed);
    }
}

pub(in crate::scheduler) fn mailbox_chunk_probe_stats(chunk_bytes: u64) -> MailboxChunkProbeStats {
    MailboxChunkProbeStats {
        chunk_bytes,
        acquire_attempts: CHUNK_PROBE.acquire_attempts.load(Ordering::Relaxed),
        spare_hits: CHUNK_PROBE.spare_hits.load(Ordering::Relaxed),
        alloc_new: CHUNK_PROBE.alloc_new.load(Ordering::Relaxed),
        recycle_cached: CHUNK_PROBE.recycle_cached.load(Ordering::Relaxed),
        recycle_dropped: CHUNK_PROBE.recycle_dropped.load(Ordering::Relaxed),
        release_spare: CHUNK_PROBE.release_spare.load(Ordering::Relaxed),
        free_total: CHUNK_PROBE.free_total.load(Ordering::Relaxed),
        cross_thread_frees: CHUNK_PROBE.cross_thread_frees.load(Ordering::Relaxed),
        current_live_chunks: CHUNK_PROBE.current_live_chunks.load(Ordering::Relaxed),
        current_spare_chunks: CHUNK_PROBE.current_spare_chunks.load(Ordering::Relaxed),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PayloadPoolProbeStats {
    pub name: &'static str,
    pub entry_bytes: u64,
    pub local_cap: u64,
    pub global_cap: u64,
    pub local_retained_entries: u64,
    pub global_retained_entries: u64,
    pub alloc_calls: u64,
    pub local_hits: u64,
    pub global_hits: u64,
    pub fresh_allocs: u64,
    pub recycle_calls: u64,
    pub local_pushes: u64,
    pub global_pushes: u64,
    pub overflow_deallocs: u64,
    pub cross_thread_recycles: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessagePoolProbeStats {
    pub mailbox_chunks: MailboxChunkProbeStats,
    pub payload_pools: [PayloadPoolProbeStats; 5],
}
