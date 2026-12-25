use super::*;

/// Logical charge breakdown of a [`RecordHeap`], in bytes.
///
/// These are the five components that sum to [`HeapStats::charged_bytes`] for
/// the same heap state. They are logical quota charges, not physical allocator
/// or OS resident bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapChargeBreakdown {
    /// Heap structure, slot table, bitmap/worklist budget and owned schemas.
    pub table_charged_bytes: u64,
    /// Overflow slab/pool charges, including pooled free capacity.
    pub overflow_charged_bytes: u64,
    /// Live bytes/str buffer charges.
    pub buffer_charged_bytes: u64,
    /// Live map node charges, counting shared nodes once.
    pub map_charged_bytes: u64,
    /// Spare buffers retained for reuse after release.
    pub spare_buffer_charged_bytes: u64,
}

impl HeapChargeBreakdown {
    /// Sum of the five components, equal to [`HeapStats::charged_bytes`] at the
    /// same heap state.
    pub fn total_bytes(&self) -> u64 {
        self.table_charged_bytes
            + self.overflow_charged_bytes
            + self.buffer_charged_bytes
            + self.map_charged_bytes
            + self.spare_buffer_charged_bytes
    }
}

impl RecordHeap {
    /// Logical charge breakdown of this heap, computed from the current state
    /// on demand without touching any per-allocation hot path.
    pub fn charge_breakdown(&self) -> HeapChargeBreakdown {
        let spare_buffer_charged_bytes = self.spare_buffers.as_deref().map_or(0, |spares| {
            spares
                .iter()
                .map(|buffer| u64::from(buffer.charged_bytes))
                .sum()
        });
        HeapChargeBreakdown {
            table_charged_bytes: u64::from(self.table_charged_bytes),
            overflow_charged_bytes: self.overflow.charged_bytes(),
            buffer_charged_bytes: u64::from(self.buffer_bytes),
            map_charged_bytes: u64::from(self.map_bytes),
            spare_buffer_charged_bytes,
        }
    }

    /// Snapshot of current overflow slab/pool width, occupancy, and waste.
    pub fn overflow_snapshot(&self) -> OverflowSnapshot {
        self.overflow.snapshot(&self.slots, self.schemas.as_slice())
    }

    #[cfg(feature = "transfer-probe")]
    pub(crate) fn spare_buffer_count(&self) -> usize {
        self.spare_buffers.as_deref().map_or(0, Vec::len)
    }
}
