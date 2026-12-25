//! Overflow storage width-distribution snapshot and transfer-probe event counters.

use super::super::{
    FULL_OVERFLOW_COUNT, INLINE_RECORD_FIELDS, LARGE_OVERFLOW_BYTES, LARGE_OVERFLOW_COUNT,
    OVERFLOW_FIELD_BYTES, SMALL_OVERFLOW_BYTES, SMALL_OVERFLOW_COUNT,
};
use super::{
    OVERFLOW_TAG_FULL, OVERFLOW_TAG_LARGE, OVERFLOW_TAG_MASK, OVERFLOW_TAG_POOL,
    OVERFLOW_TAG_POOL_LARGE, OVERFLOW_TAG_POOL_SMALL, OVERFLOW_TAG_SMALL, OverflowStorage,
};
use crate::heap::{Schema, Slot};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverflowSnapshot {
    /// Actual slab/pool entry width in bytes (0, 16, 48, or 112).
    pub actual_entry_bytes: u64,
    /// Total entry capacity currently allocated.
    pub capacity: usize,
    /// Live overflow entries currently referenced by occupied slots.
    pub live_entries: usize,
    /// Free entry slots retained inside the pool (`capacity - live_entries`).
    pub free_entries: usize,
    /// Bytes wasted by wider-than-needed slab width across live entries.
    pub live_width_waste_bytes: u64,
    /// Bytes held by unused entries (`free_entries * actual_entry_bytes`).
    pub free_entry_bytes: u64,
    /// Total charged bytes for overflow storage.
    pub charged_bytes: u64,
    /// Live entries needing Small (3..=4 total fields, 16 B).
    pub live_small_needed: usize,
    /// Live entries needing Full (5..=8 total fields, 48 B).
    pub live_full_needed: usize,
    /// Live entries needing Large (9..=16 total fields, 112 B).
    pub live_large_needed: usize,
}

impl OverflowStorage {
    pub(in crate::heap) fn snapshot(&self, slots: &[Slot], schemas: &[Schema]) -> OverflowSnapshot {
        let (actual_entry_bytes, capacity) = if self.raw == 0 {
            (0, 0)
        } else {
            match self.raw & OVERFLOW_TAG_MASK {
                OVERFLOW_TAG_SMALL => (SMALL_OVERFLOW_BYTES, 1),
                OVERFLOW_TAG_FULL => (OVERFLOW_FIELD_BYTES, 1),
                OVERFLOW_TAG_LARGE => (LARGE_OVERFLOW_BYTES, 1),
                OVERFLOW_TAG_POOL_SMALL => {
                    let pool = self
                        .as_pool_ref::<SMALL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_SMALL)
                        .unwrap();
                    (SMALL_OVERFLOW_BYTES, pool.entries.len())
                }
                OVERFLOW_TAG_POOL => {
                    let pool = self
                        .as_pool_ref::<FULL_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL)
                        .unwrap();
                    (OVERFLOW_FIELD_BYTES, pool.entries.len())
                }
                OVERFLOW_TAG_POOL_LARGE => {
                    let pool = self
                        .as_pool_ref::<LARGE_OVERFLOW_COUNT>(OVERFLOW_TAG_POOL_LARGE)
                        .unwrap();
                    (LARGE_OVERFLOW_BYTES, pool.entries.len())
                }
                _ => unreachable!(),
            }
        };
        let mut live_entries = 0usize;
        let mut live_width_waste_bytes = 0u64;
        let mut live_small_needed = 0usize;
        let mut live_full_needed = 0usize;
        let mut live_large_needed = 0usize;
        for slot in slots {
            if slot.occupied && slot.extra.overflow_index().is_some() {
                live_entries += 1;
                let ov_fields = schemas[usize::from(slot.layout)]
                    .count
                    .saturating_sub(INLINE_RECORD_FIELDS);
                let min_bytes = if ov_fields <= SMALL_OVERFLOW_COUNT {
                    live_small_needed += 1;
                    SMALL_OVERFLOW_BYTES
                } else if ov_fields <= FULL_OVERFLOW_COUNT {
                    live_full_needed += 1;
                    OVERFLOW_FIELD_BYTES
                } else {
                    live_large_needed += 1;
                    LARGE_OVERFLOW_BYTES
                };
                live_width_waste_bytes += actual_entry_bytes.saturating_sub(min_bytes);
            }
        }
        let free_entries = capacity.saturating_sub(live_entries);
        OverflowSnapshot {
            actual_entry_bytes,
            capacity,
            live_entries,
            free_entries,
            live_width_waste_bytes,
            free_entry_bytes: free_entries as u64 * actual_entry_bytes,
            charged_bytes: self.charged_bytes(),
            live_small_needed,
            live_full_needed,
            live_large_needed,
        }
    }
}

#[cfg(feature = "transfer-probe")]
pub(crate) mod events {
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct OverflowProbeStats {
        pub grow_count: u64,
        pub grow_copy_bytes: u64,
        pub compact_count: u64,
        pub compact_copy_bytes: u64,
        pub upgrade_count: u64,
        pub upgrade_copy_bytes: u64,
    }

    static GROW_COUNT: AtomicU64 = AtomicU64::new(0);
    static GROW_COPY_BYTES: AtomicU64 = AtomicU64::new(0);
    static COMPACT_COUNT: AtomicU64 = AtomicU64::new(0);
    static COMPACT_COPY_BYTES: AtomicU64 = AtomicU64::new(0);
    static UPGRADE_COUNT: AtomicU64 = AtomicU64::new(0);
    static UPGRADE_COPY_BYTES: AtomicU64 = AtomicU64::new(0);

    #[inline]
    pub(in crate::heap::storage::overflow) fn record_grow(copy_bytes: u64) {
        GROW_COUNT.fetch_add(1, Ordering::Relaxed);
        GROW_COPY_BYTES.fetch_add(copy_bytes, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::heap::storage::overflow) fn record_compact(copy_bytes: u64) {
        COMPACT_COUNT.fetch_add(1, Ordering::Relaxed);
        COMPACT_COPY_BYTES.fetch_add(copy_bytes, Ordering::Relaxed);
    }

    #[inline]
    pub(in crate::heap::storage::overflow) fn record_upgrade(copy_bytes: u64) {
        UPGRADE_COUNT.fetch_add(1, Ordering::Relaxed);
        UPGRADE_COPY_BYTES.fetch_add(copy_bytes, Ordering::Relaxed);
    }

    pub fn overflow_probe_stats() -> OverflowProbeStats {
        OverflowProbeStats {
            grow_count: GROW_COUNT.load(Ordering::Relaxed),
            grow_copy_bytes: GROW_COPY_BYTES.load(Ordering::Relaxed),
            compact_count: COMPACT_COUNT.load(Ordering::Relaxed),
            compact_copy_bytes: COMPACT_COPY_BYTES.load(Ordering::Relaxed),
            upgrade_count: UPGRADE_COUNT.load(Ordering::Relaxed),
            upgrade_copy_bytes: UPGRADE_COPY_BYTES.load(Ordering::Relaxed),
        }
    }
}
