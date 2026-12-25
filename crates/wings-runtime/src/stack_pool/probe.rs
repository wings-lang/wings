//! Transfer-probe counters for on-demand coroutine stack pool retention.

use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StackPoolProbeStats {
    pub current_active: u64,
    pub peak_active: u64,
    pub current_cached: u64,
    pub peak_cached: u64,
    pub current_reserved_bytes: u64,
    pub peak_reserved_bytes: u64,
    pub cache_hits: u64,
    pub fresh_allocs: u64,
    pub evictions: u64,
    pub page_reclaims: u64,
    pub page_reclaim_bytes: u64,
}

struct Probe {
    current_active: AtomicU64,
    peak_active: AtomicU64,
    current_cached: AtomicU64,
    peak_cached: AtomicU64,
    current_reserved_bytes: AtomicU64,
    peak_reserved_bytes: AtomicU64,
    cache_hits: AtomicU64,
    fresh_allocs: AtomicU64,
    evictions: AtomicU64,
    page_reclaims: AtomicU64,
    page_reclaim_bytes: AtomicU64,
}

static PROBE: Probe = Probe {
    current_active: AtomicU64::new(0),
    peak_active: AtomicU64::new(0),
    current_cached: AtomicU64::new(0),
    peak_cached: AtomicU64::new(0),
    current_reserved_bytes: AtomicU64::new(0),
    peak_reserved_bytes: AtomicU64::new(0),
    cache_hits: AtomicU64::new(0),
    fresh_allocs: AtomicU64::new(0),
    evictions: AtomicU64::new(0),
    page_reclaims: AtomicU64::new(0),
    page_reclaim_bytes: AtomicU64::new(0),
};

#[inline]
fn update_peak(peak: &AtomicU64, value: u64) {
    let mut cur = peak.load(Ordering::Relaxed);
    while value > cur {
        match peak.compare_exchange_weak(cur, value, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

#[inline]
pub(super) fn record_active_inc() {
    let next = PROBE.current_active.fetch_add(1, Ordering::Relaxed) + 1;
    update_peak(&PROBE.peak_active, next);
}

#[inline]
pub(super) fn record_active_dec() {
    PROBE.current_active.fetch_sub(1, Ordering::Relaxed);
}

#[inline]
pub(super) fn record_cache_hit() {
    PROBE.cache_hits.fetch_add(1, Ordering::Relaxed);
    PROBE.current_cached.fetch_sub(1, Ordering::Relaxed);
}

#[inline]
pub(super) fn record_fresh_alloc(slot_bytes: usize) {
    PROBE.fresh_allocs.fetch_add(1, Ordering::Relaxed);
    let next = PROBE
        .current_reserved_bytes
        .fetch_add(slot_bytes as u64, Ordering::Relaxed)
        + slot_bytes as u64;
    update_peak(&PROBE.peak_reserved_bytes, next);
}

#[inline]
pub(super) fn record_cache_push() {
    let next = PROBE.current_cached.fetch_add(1, Ordering::Relaxed) + 1;
    update_peak(&PROBE.peak_cached, next);
}

#[inline]
pub(super) fn record_eviction(slot_bytes: usize) {
    PROBE.evictions.fetch_add(1, Ordering::Relaxed);
    PROBE
        .current_reserved_bytes
        .fetch_sub(slot_bytes as u64, Ordering::Relaxed);
}

#[inline]
pub(super) fn record_page_reclaim(bytes: usize) {
    PROBE.page_reclaims.fetch_add(1, Ordering::Relaxed);
    PROBE
        .page_reclaim_bytes
        .fetch_add(bytes as u64, Ordering::Relaxed);
}

pub fn stack_pool_probe_stats() -> StackPoolProbeStats {
    StackPoolProbeStats {
        current_active: PROBE.current_active.load(Ordering::Relaxed),
        peak_active: PROBE.peak_active.load(Ordering::Relaxed),
        current_cached: PROBE.current_cached.load(Ordering::Relaxed),
        peak_cached: PROBE.peak_cached.load(Ordering::Relaxed),
        current_reserved_bytes: PROBE.current_reserved_bytes.load(Ordering::Relaxed),
        peak_reserved_bytes: PROBE.peak_reserved_bytes.load(Ordering::Relaxed),
        cache_hits: PROBE.cache_hits.load(Ordering::Relaxed),
        fresh_allocs: PROBE.fresh_allocs.load(Ordering::Relaxed),
        evictions: PROBE.evictions.load(Ordering::Relaxed),
        page_reclaims: PROBE.page_reclaims.load(Ordering::Relaxed),
        page_reclaim_bytes: PROBE.page_reclaim_bytes.load(Ordering::Relaxed),
    }
}
