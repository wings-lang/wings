//! Transfer-probe counters for per-heap `spare_buffers` reuse, eviction, and draining.

use std::sync::atomic::{AtomicU64, Ordering};

pub const SPARE_BUFFER_BUCKETS: usize = 6;

pub const SPARE_BUFFER_BUCKET_LABELS: [&str; SPARE_BUFFER_BUCKETS] = [
    "<=64B",
    "65..=256B",
    "257..=1024B",
    "1025..=4096B",
    "4097..=16384B",
    ">16384B",
];

#[inline]
pub fn spare_buffer_bucket(bytes: usize) -> usize {
    if bytes <= 64 {
        0
    } else if bytes <= 256 {
        1
    } else if bytes <= 1024 {
        2
    } else if bytes <= 4096 {
        3
    } else if bytes <= 16384 {
        4
    } else {
        5
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SpareBufferProbeStats {
    pub take_attempts: [u64; SPARE_BUFFER_BUCKETS],
    pub take_hits: [u64; SPARE_BUFFER_BUCKETS],
    pub push_count: [u64; SPARE_BUFFER_BUCKETS],
    pub evict_count: [u64; SPARE_BUFFER_BUCKETS],
    pub drain_count: [u64; SPARE_BUFFER_BUCKETS],
    pub drain_bytes: [u64; SPARE_BUFFER_BUCKETS],
}

impl SpareBufferProbeStats {
    pub fn delta_since(self, before: Self) -> Self {
        let mut out = Self::default();
        for i in 0..SPARE_BUFFER_BUCKETS {
            out.take_attempts[i] = self.take_attempts[i].saturating_sub(before.take_attempts[i]);
            out.take_hits[i] = self.take_hits[i].saturating_sub(before.take_hits[i]);
            out.push_count[i] = self.push_count[i].saturating_sub(before.push_count[i]);
            out.evict_count[i] = self.evict_count[i].saturating_sub(before.evict_count[i]);
            out.drain_count[i] = self.drain_count[i].saturating_sub(before.drain_count[i]);
            out.drain_bytes[i] = self.drain_bytes[i].saturating_sub(before.drain_bytes[i]);
        }
        out
    }
}

struct SpareBufferProbe {
    take_attempts: [AtomicU64; SPARE_BUFFER_BUCKETS],
    take_hits: [AtomicU64; SPARE_BUFFER_BUCKETS],
    push_count: [AtomicU64; SPARE_BUFFER_BUCKETS],
    evict_count: [AtomicU64; SPARE_BUFFER_BUCKETS],
    drain_count: [AtomicU64; SPARE_BUFFER_BUCKETS],
    drain_bytes: [AtomicU64; SPARE_BUFFER_BUCKETS],
}

impl SpareBufferProbe {
    const fn new() -> Self {
        Self {
            take_attempts: [const { AtomicU64::new(0) }; SPARE_BUFFER_BUCKETS],
            take_hits: [const { AtomicU64::new(0) }; SPARE_BUFFER_BUCKETS],
            push_count: [const { AtomicU64::new(0) }; SPARE_BUFFER_BUCKETS],
            evict_count: [const { AtomicU64::new(0) }; SPARE_BUFFER_BUCKETS],
            drain_count: [const { AtomicU64::new(0) }; SPARE_BUFFER_BUCKETS],
            drain_bytes: [const { AtomicU64::new(0) }; SPARE_BUFFER_BUCKETS],
        }
    }
}

static PROBE: SpareBufferProbe = SpareBufferProbe::new();

#[inline]
pub(crate) fn record_take_attempt(bytes: usize) {
    PROBE.take_attempts[spare_buffer_bucket(bytes)].fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_take_hit(bytes: usize) {
    PROBE.take_hits[spare_buffer_bucket(bytes)].fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_push(bytes: usize) {
    PROBE.push_count[spare_buffer_bucket(bytes)].fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_evict(bytes: usize) {
    PROBE.evict_count[spare_buffer_bucket(bytes)].fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_drain(bytes: usize) {
    let bucket = spare_buffer_bucket(bytes);
    PROBE.drain_count[bucket].fetch_add(1, Ordering::Relaxed);
    PROBE.drain_bytes[bucket].fetch_add(bytes as u64, Ordering::Relaxed);
}

pub fn spare_buffer_probe_stats() -> SpareBufferProbeStats {
    let mut out = SpareBufferProbeStats::default();
    for i in 0..SPARE_BUFFER_BUCKETS {
        out.take_attempts[i] = PROBE.take_attempts[i].load(Ordering::Relaxed);
        out.take_hits[i] = PROBE.take_hits[i].load(Ordering::Relaxed);
        out.push_count[i] = PROBE.push_count[i].load(Ordering::Relaxed);
        out.evict_count[i] = PROBE.evict_count[i].load(Ordering::Relaxed);
        out.drain_count[i] = PROBE.drain_count[i].load(Ordering::Relaxed);
        out.drain_bytes[i] = PROBE.drain_bytes[i].load(Ordering::Relaxed);
    }
    out
}
