//! Transfer-probe counters for heap slot allocations, in-place reuse, and GC.

use std::sync::atomic::{AtomicU64, Ordering};

const NAMED_BUCKETS: usize = 128;
const INT_SLICE_BUCKET: usize = 3 + NAMED_BUCKETS;
const MAP_BUCKET: usize = INT_SLICE_BUCKET + 1;
const STRING_BUCKET: usize = INT_SLICE_BUCKET + 2;
const BYTES_BUCKET: usize = INT_SLICE_BUCKET + 3;
const OTHER_BUCKET: usize = INT_SLICE_BUCKET + 4;
/// Buckets for `new_slots_by_layout`: 0 empty list, 1 cons list, 2 cons ref
/// list, 3..3+128 named record schemas, then int slice, map, string, bytes,
/// and any other layout.
use crate::SLOT_PROBE_LAYOUT_BUCKETS;
const _: () = assert!(SLOT_PROBE_LAYOUT_BUCKETS == OTHER_BUCKET + 1);

fn layout_bucket(layout: u16) -> usize {
    match layout {
        0..=2 => usize::from(layout),
        wings_abi::HEAP_LAYOUT_INT_SLICE => INT_SLICE_BUCKET,
        wings_abi::HEAP_LAYOUT_MAP => MAP_BUCKET,
        wings_abi::HEAP_LAYOUT_STRING => STRING_BUCKET,
        wings_abi::HEAP_LAYOUT_BYTES => BYTES_BUCKET,
        named
            if named >= wings_abi::HEAP_LAYOUT_NAMED_BASE
                && usize::from(named - wings_abi::HEAP_LAYOUT_NAMED_BASE) < NAMED_BUCKETS =>
        {
            usize::from(named)
        }
        _ => OTHER_BUCKET,
    }
}

/// Human-readable label for one bucket, resolving named record schemas.
pub fn slot_probe_layout_label(bucket: usize, records: &[wings_abi::RecordSchema]) -> String {
    match bucket {
        0 => "empty_list".into(),
        1 => "cons_list".into(),
        2 => "cons_ref_list".into(),
        INT_SLICE_BUCKET => "int_slice".into(),
        MAP_BUCKET => "map".into(),
        STRING_BUCKET => "string".into(),
        BYTES_BUCKET => "bytes".into(),
        OTHER_BUCKET => "other".into(),
        named => {
            let schema = named.saturating_sub(usize::from(wings_abi::HEAP_LAYOUT_NAMED_BASE));
            records
                .get(schema)
                .map_or_else(|| format!("named_{schema}"), |record| record.name.clone())
        }
    }
}

/// Cumulative heap slot probe counters since process start.
///
/// Only maintained when the `transfer-probe` feature is enabled. Read deltas
/// around a measured window with [`heap_slot_probe_stats`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapSlotProbeStats {
    /// New slots occupied by the generated inline allocation fast path.
    pub inline_new_slots: u64,
    /// New slots occupied by runtime slow-path allocation.
    pub slow_new_slots: u64,
    /// Inline donor reuse hits that overwrote an existing slot in place.
    pub inplace_reuse_slots: u64,
    /// New slot occupancy grouped by layout bucket.
    pub new_slots_by_layout: [u64; SLOT_PROBE_LAYOUT_BUCKETS],
    /// Completed minor collections that reclaimed or promoted slots.
    pub gc_minor_count: u64,
    /// Completed full collections.
    pub gc_full_count: u64,
    /// Sum of live slots before each recorded collection.
    pub gc_live_before_slots: u64,
    /// Sum of live slots retained after each recorded collection.
    pub gc_live_after_slots: u64,
    /// Sum of slots reclaimed by recorded collections.
    pub gc_reclaimed_slots: u64,
}

impl Default for HeapSlotProbeStats {
    fn default() -> Self {
        Self {
            inline_new_slots: 0,
            slow_new_slots: 0,
            inplace_reuse_slots: 0,
            new_slots_by_layout: [0; SLOT_PROBE_LAYOUT_BUCKETS],
            gc_minor_count: 0,
            gc_full_count: 0,
            gc_live_before_slots: 0,
            gc_live_after_slots: 0,
            gc_reclaimed_slots: 0,
        }
    }
}

struct SlotProbe {
    inline_new_slots: AtomicU64,
    slow_new_slots: AtomicU64,
    inplace_reuse_slots: AtomicU64,
    new_slots_by_layout: [AtomicU64; SLOT_PROBE_LAYOUT_BUCKETS],
    gc_minor_count: AtomicU64,
    gc_full_count: AtomicU64,
    gc_live_before_slots: AtomicU64,
    gc_live_after_slots: AtomicU64,
    gc_reclaimed_slots: AtomicU64,
}

impl SlotProbe {
    const fn new() -> Self {
        Self {
            inline_new_slots: AtomicU64::new(0),
            slow_new_slots: AtomicU64::new(0),
            inplace_reuse_slots: AtomicU64::new(0),
            new_slots_by_layout: [const { AtomicU64::new(0) }; SLOT_PROBE_LAYOUT_BUCKETS],
            gc_minor_count: AtomicU64::new(0),
            gc_full_count: AtomicU64::new(0),
            gc_live_before_slots: AtomicU64::new(0),
            gc_live_after_slots: AtomicU64::new(0),
            gc_reclaimed_slots: AtomicU64::new(0),
        }
    }

    #[inline]
    fn record_inline_new_slot(&self, layout: u16) {
        self.inline_new_slots.fetch_add(1, Ordering::Relaxed);
        self.new_slots_by_layout[layout_bucket(layout)].fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn record_slow_new_slot(&self, layout: u16) {
        self.slow_new_slots.fetch_add(1, Ordering::Relaxed);
        self.new_slots_by_layout[layout_bucket(layout)].fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    fn record_inplace_reuses(&self, count: u64) {
        self.inplace_reuse_slots.fetch_add(count, Ordering::Relaxed);
    }

    #[inline]
    fn record_collection(&self, minor: bool, before: usize, retained: usize, reclaimed: usize) {
        if minor {
            self.gc_minor_count.fetch_add(1, Ordering::Relaxed);
        } else {
            self.gc_full_count.fetch_add(1, Ordering::Relaxed);
        }
        self.gc_live_before_slots
            .fetch_add(before as u64, Ordering::Relaxed);
        self.gc_live_after_slots
            .fetch_add(retained as u64, Ordering::Relaxed);
        self.gc_reclaimed_slots
            .fetch_add(reclaimed as u64, Ordering::Relaxed);
    }

    fn snapshot(&self) -> HeapSlotProbeStats {
        HeapSlotProbeStats {
            inline_new_slots: self.inline_new_slots.load(Ordering::Relaxed),
            slow_new_slots: self.slow_new_slots.load(Ordering::Relaxed),
            inplace_reuse_slots: self.inplace_reuse_slots.load(Ordering::Relaxed),
            new_slots_by_layout: std::array::from_fn(|index| {
                self.new_slots_by_layout[index].load(Ordering::Relaxed)
            }),
            gc_minor_count: self.gc_minor_count.load(Ordering::Relaxed),
            gc_full_count: self.gc_full_count.load(Ordering::Relaxed),
            gc_live_before_slots: self.gc_live_before_slots.load(Ordering::Relaxed),
            gc_live_after_slots: self.gc_live_after_slots.load(Ordering::Relaxed),
            gc_reclaimed_slots: self.gc_reclaimed_slots.load(Ordering::Relaxed),
        }
    }
}

static GLOBAL_PROBE: SlotProbe = SlotProbe::new();

#[inline]
fn with_probe(record: impl FnOnce(&SlotProbe)) {
    #[cfg(test)]
    {
        let mut pending = Some(record);
        TEST_PROBE.with(|cell| {
            if let Some(probe) = cell.borrow().as_deref()
                && let Some(record) = pending.take()
            {
                record(probe);
            }
        });
        if let Some(record) = pending {
            record(&GLOBAL_PROBE);
        }
    }
    #[cfg(not(test))]
    record(&GLOBAL_PROBE);
}

#[cfg(test)]
thread_local! {
    static TEST_PROBE: std::cell::RefCell<Option<std::rc::Rc<SlotProbe>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test-only probe instance installed on the current thread so exact counter
/// assertions do not observe allocations from tests running in parallel.
#[cfg(test)]
pub(crate) struct SlotProbeGuard {
    previous: Option<std::rc::Rc<SlotProbe>>,
}

#[cfg(test)]
impl SlotProbeGuard {
    pub(crate) fn new() -> Self {
        let probe = std::rc::Rc::new(SlotProbe::new());
        let previous = TEST_PROBE.with(|cell| cell.borrow_mut().replace(probe));
        Self { previous }
    }

    pub(crate) fn stats(&self) -> HeapSlotProbeStats {
        TEST_PROBE.with(|cell| {
            cell.borrow()
                .as_deref()
                .expect("slot probe guard")
                .snapshot()
        })
    }
}

#[cfg(test)]
impl Drop for SlotProbeGuard {
    fn drop(&mut self) {
        TEST_PROBE.with(|cell| {
            *cell.borrow_mut() = self.previous.take();
        });
    }
}

#[inline]
pub(crate) fn record_slow_new_slot(layout: u16) {
    with_probe(|probe| probe.record_slow_new_slot(layout));
}

/// Records the consecutive slot range committed by the generated inline fast
/// path. Each inline allocation bumps `heap_free_hint` by one, so the range
/// `[free_hint - inline_allocs, free_hint)` is exact.
#[inline]
pub(super) fn record_inline_commit(slots: &[super::Slot], free_hint: u32, inline_allocs: u32) {
    let end = (free_hint as usize).min(slots.len());
    let start = end.saturating_sub(inline_allocs as usize);
    with_probe(|probe| {
        for slot in &slots[start..end] {
            probe.record_inline_new_slot(slot.layout);
        }
    });
}

#[inline]
pub(crate) fn record_inplace_reuses(count: u64) {
    with_probe(|probe| probe.record_inplace_reuses(count));
}

#[inline]
pub(crate) fn record_collection(minor: bool, before: usize, retained: usize, reclaimed: usize) {
    with_probe(|probe| probe.record_collection(minor, before, retained, reclaimed));
}

/// Snapshot the cumulative heap slot probe counters.
pub fn heap_slot_probe_stats() -> HeapSlotProbeStats {
    GLOBAL_PROBE.snapshot()
}
