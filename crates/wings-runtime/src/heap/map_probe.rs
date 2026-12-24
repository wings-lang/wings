//! Transfer-probe counters for HAMT map updates and node allocations.

use std::sync::atomic::{AtomicU64, Ordering};

/// Cumulative HAMT probe counters since process start.
///
/// Only maintained when the `transfer-probe` feature is enabled. Read deltas
/// around a measured window with [`map_probe_stats`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MapProbeStats {
    /// `map.set` operations attempted, including in-place and copy paths.
    pub map_set_count: u64,
    /// `map.set` operations completed by the in-place scalar fast path.
    pub map_inplace_success_count: u64,
    /// New root nodes allocated by insert/remove updates.
    pub map_root_rebuild_count: u64,
    /// Direct entries stored in all allocated branch nodes.
    pub map_branch_entry_count: u64,
    /// Child node references stored in all allocated branch nodes.
    pub map_branch_child_count: u64,
    /// Cumulative bytes requested for all newly allocated HAMT nodes.
    pub map_node_allocated_bytes: u64,
    /// Cumulative bytes requested for newly allocated root nodes.
    pub map_root_allocated_bytes: u64,
}

static MAP_SET_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_SUCCESS_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_ROOT_REBUILD_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_BRANCH_ENTRY_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_BRANCH_CHILD_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_NODE_ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
static MAP_ROOT_ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);

#[inline]
pub(crate) fn record_map_set() {
    MAP_SET_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_inplace_success() {
    MAP_INPLACE_SUCCESS_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_node_alloc(bytes: u64) {
    MAP_NODE_ALLOCATED_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_root_rebuild(bytes: u64) {
    MAP_ROOT_REBUILD_COUNT.fetch_add(1, Ordering::Relaxed);
    MAP_ROOT_ALLOCATED_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_branch_alloc(entries: u64, children: u64) {
    MAP_BRANCH_ENTRY_COUNT.fetch_add(entries, Ordering::Relaxed);
    MAP_BRANCH_CHILD_COUNT.fetch_add(children, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_branch_node_alloc(bytes: u64, entries: u64, children: u64) {
    record_node_alloc(bytes);
    record_branch_alloc(entries, children);
}

pub(super) fn branch_shape(slots: &[super::map::HamtSlot]) -> (u64, u64) {
    let mut entries = 0u64;
    let mut children = 0u64;
    for slot in slots {
        match slot {
            super::map::HamtSlot::Entry(_) => entries += 1,
            super::map::HamtSlot::Sub(_) => children += 1,
        }
    }
    (entries, children)
}

/// Snapshot the cumulative HAMT probe counters.
pub fn map_probe_stats() -> MapProbeStats {
    MapProbeStats {
        map_set_count: MAP_SET_COUNT.load(Ordering::Relaxed),
        map_inplace_success_count: MAP_INPLACE_SUCCESS_COUNT.load(Ordering::Relaxed),
        map_root_rebuild_count: MAP_ROOT_REBUILD_COUNT.load(Ordering::Relaxed),
        map_branch_entry_count: MAP_BRANCH_ENTRY_COUNT.load(Ordering::Relaxed),
        map_branch_child_count: MAP_BRANCH_CHILD_COUNT.load(Ordering::Relaxed),
        map_node_allocated_bytes: MAP_NODE_ALLOCATED_BYTES.load(Ordering::Relaxed),
        map_root_allocated_bytes: MAP_ROOT_ALLOCATED_BYTES.load(Ordering::Relaxed),
    }
}
