//! Transfer-probe counters for HAMT map updates and node allocations.

use std::sync::atomic::{AtomicU64, Ordering};

const SHARED_DEPTH_BUCKETS: usize = 16;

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
    /// In-place successes that updated the whole path without allocating.
    pub map_inplace_full_success_count: u64,
    /// In-place successes that reused exclusive ancestors and copied a shared path.
    pub map_inplace_partial_success_count: u64,
    /// Ancestor nodes reused in place across partial successes.
    pub map_inplace_reused_ancestor_count: u64,
    /// Newly allocated nodes copied by partial successes.
    pub map_inplace_copied_node_count: u64,
    /// Partial-reuse attempts that failed to allocate and fell back to the copy path.
    pub map_inplace_partial_fallback_count: u64,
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
    /// `map.set` operations where the compiler did not request in-place reuse.
    pub map_inplace_not_requested_count: u64,
    /// In-place attempts rejected because the committed state owns the map.
    pub map_inplace_committed_count: u64,
    /// In-place attempts rejected because the heap slot is not unique.
    pub map_inplace_slot_shared_count: u64,
    /// In-place attempts rejected because the root node is shared.
    pub map_inplace_root_shared_count: u64,
    /// In-place attempts that encountered a shared descendant node.
    pub map_inplace_child_shared_count: u64,
    /// In-place attempts rejected because the key is absent from the map.
    pub map_inplace_missing_key_count: u64,
    /// In-place attempts rejected for non-scalar maps or invalid references.
    pub map_inplace_unsupported_count: u64,
    /// First shared-node depth histogram for root-shared and partial attempts;
    /// index 0 is the root, 15 is 15+.
    pub map_inplace_shared_depth: [u64; SHARED_DEPTH_BUCKETS],
}

static MAP_SET_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_SUCCESS_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_FULL_SUCCESS_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_PARTIAL_SUCCESS_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_REUSED_ANCESTOR_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_COPIED_NODE_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_PARTIAL_FALLBACK_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_ROOT_REBUILD_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_BRANCH_ENTRY_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_BRANCH_CHILD_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_NODE_ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
static MAP_ROOT_ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_NOT_REQUESTED_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_COMMITTED_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_SLOT_SHARED_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_ROOT_SHARED_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_CHILD_SHARED_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_MISSING_KEY_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_UNSUPPORTED_COUNT: AtomicU64 = AtomicU64::new(0);
static MAP_INPLACE_SHARED_DEPTH: [AtomicU64; SHARED_DEPTH_BUCKETS] =
    [const { AtomicU64::new(0) }; SHARED_DEPTH_BUCKETS];

#[inline]
pub(crate) fn record_map_set() {
    MAP_SET_COUNT.fetch_add(1, Ordering::Relaxed);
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

#[inline]
pub(crate) fn record_inplace_not_requested() {
    MAP_INPLACE_NOT_REQUESTED_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_inplace_committed() {
    MAP_INPLACE_COMMITTED_COUNT.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn record_shared_depth(depth: u32) {
    let bucket = (depth as usize).min(SHARED_DEPTH_BUCKETS - 1);
    MAP_INPLACE_SHARED_DEPTH[bucket].fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn record_inplace_outcome(outcome: super::map_storage::InplaceOutcome) -> bool {
    use super::map_storage::InplaceOutcome;
    match outcome {
        InplaceOutcome::FullSuccess => {
            MAP_INPLACE_SUCCESS_COUNT.fetch_add(1, Ordering::Relaxed);
            MAP_INPLACE_FULL_SUCCESS_COUNT.fetch_add(1, Ordering::Relaxed);
            true
        }
        InplaceOutcome::PartialSuccess {
            reused_ancestors,
            copied_nodes,
        } => {
            MAP_INPLACE_SUCCESS_COUNT.fetch_add(1, Ordering::Relaxed);
            MAP_INPLACE_PARTIAL_SUCCESS_COUNT.fetch_add(1, Ordering::Relaxed);
            MAP_INPLACE_REUSED_ANCESTOR_COUNT
                .fetch_add(u64::from(reused_ancestors), Ordering::Relaxed);
            MAP_INPLACE_COPIED_NODE_COUNT.fetch_add(u64::from(copied_nodes), Ordering::Relaxed);
            MAP_INPLACE_CHILD_SHARED_COUNT.fetch_add(1, Ordering::Relaxed);
            record_shared_depth(reused_ancestors);
            true
        }
        InplaceOutcome::PartialFallback { shared_depth } => {
            MAP_INPLACE_PARTIAL_FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
            MAP_INPLACE_CHILD_SHARED_COUNT.fetch_add(1, Ordering::Relaxed);
            record_shared_depth(shared_depth);
            false
        }
        InplaceOutcome::SlotShared => {
            MAP_INPLACE_SLOT_SHARED_COUNT.fetch_add(1, Ordering::Relaxed);
            false
        }
        InplaceOutcome::Unsupported => {
            MAP_INPLACE_UNSUPPORTED_COUNT.fetch_add(1, Ordering::Relaxed);
            false
        }
        InplaceOutcome::MissingKey => {
            MAP_INPLACE_MISSING_KEY_COUNT.fetch_add(1, Ordering::Relaxed);
            false
        }
        InplaceOutcome::RootShared => {
            MAP_INPLACE_ROOT_SHARED_COUNT.fetch_add(1, Ordering::Relaxed);
            record_shared_depth(0);
            false
        }
    }
}

/// Snapshot the cumulative HAMT probe counters.
pub fn map_probe_stats() -> MapProbeStats {
    MapProbeStats {
        map_set_count: MAP_SET_COUNT.load(Ordering::Relaxed),
        map_inplace_success_count: MAP_INPLACE_SUCCESS_COUNT.load(Ordering::Relaxed),
        map_inplace_full_success_count: MAP_INPLACE_FULL_SUCCESS_COUNT.load(Ordering::Relaxed),
        map_inplace_partial_success_count: MAP_INPLACE_PARTIAL_SUCCESS_COUNT
            .load(Ordering::Relaxed),
        map_inplace_reused_ancestor_count: MAP_INPLACE_REUSED_ANCESTOR_COUNT
            .load(Ordering::Relaxed),
        map_inplace_copied_node_count: MAP_INPLACE_COPIED_NODE_COUNT.load(Ordering::Relaxed),
        map_inplace_partial_fallback_count: MAP_INPLACE_PARTIAL_FALLBACK_COUNT
            .load(Ordering::Relaxed),
        map_root_rebuild_count: MAP_ROOT_REBUILD_COUNT.load(Ordering::Relaxed),
        map_branch_entry_count: MAP_BRANCH_ENTRY_COUNT.load(Ordering::Relaxed),
        map_branch_child_count: MAP_BRANCH_CHILD_COUNT.load(Ordering::Relaxed),
        map_node_allocated_bytes: MAP_NODE_ALLOCATED_BYTES.load(Ordering::Relaxed),
        map_root_allocated_bytes: MAP_ROOT_ALLOCATED_BYTES.load(Ordering::Relaxed),
        map_inplace_not_requested_count: MAP_INPLACE_NOT_REQUESTED_COUNT.load(Ordering::Relaxed),
        map_inplace_committed_count: MAP_INPLACE_COMMITTED_COUNT.load(Ordering::Relaxed),
        map_inplace_slot_shared_count: MAP_INPLACE_SLOT_SHARED_COUNT.load(Ordering::Relaxed),
        map_inplace_root_shared_count: MAP_INPLACE_ROOT_SHARED_COUNT.load(Ordering::Relaxed),
        map_inplace_child_shared_count: MAP_INPLACE_CHILD_SHARED_COUNT.load(Ordering::Relaxed),
        map_inplace_missing_key_count: MAP_INPLACE_MISSING_KEY_COUNT.load(Ordering::Relaxed),
        map_inplace_unsupported_count: MAP_INPLACE_UNSUPPORTED_COUNT.load(Ordering::Relaxed),
        map_inplace_shared_depth: std::array::from_fn(|index| {
            MAP_INPLACE_SHARED_DEPTH[index].load(Ordering::Relaxed)
        }),
    }
}
