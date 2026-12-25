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

/// Detailed breakdown of [`HeapChargeBreakdown::table_charged_bytes`], comparing
/// the logical quota budget (`table_bytes`) with actually materialized heap
/// allocations (slot table, inline vs. heap bitmaps, lazy GC worklist, and
/// owned vs. shared schemas).
///
/// This is a sub-breakdown of `table_charged_bytes` and must NOT be added to
/// [`HeapChargeBreakdown::total_bytes`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeapTableBreakdown {
    pub slot_capacity: usize,
    pub struct_bytes: u64,
    pub slot_table_bytes: u64,
    pub bitmap_budget_bytes: u64,
    /// Actual heap-allocated bitmap bytes (`free_bits` + `nursery.old_bits`), 0 when `slot_capacity <= 64` (inline).
    pub bitmap_materialized_bytes: u64,
    pub worklist_budget_bytes: u64,
    /// Actual heap-allocated worklist bytes (`0` until GC lazily allocates it for `slot_capacity > 64`).
    pub worklist_materialized_bytes: u64,
    pub schema_budget_bytes: u64,
    pub schema_materialized_bytes: u64,
}

impl HeapTableBreakdown {
    /// Logical budget sum, equal to [`HeapChargeBreakdown::table_charged_bytes`].
    pub fn total_budget_bytes(&self) -> u64 {
        self.struct_bytes
            + self.slot_table_bytes
            + self.bitmap_budget_bytes
            + self.worklist_budget_bytes
            + self.schema_budget_bytes
    }

    /// Actually materialized heap storage backing the table (excluding `RecordHeap` itself).
    pub fn total_materialized_heap_bytes(&self) -> u64 {
        self.slot_table_bytes
            + self.bitmap_materialized_bytes
            + self.worklist_materialized_bytes
            + self.schema_materialized_bytes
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

    /// Detailed breakdown of `table_charged_bytes` (budget vs. materialized).
    pub fn table_breakdown(&self) -> HeapTableBreakdown {
        let cap = self.slots.len();
        let bitmap_words = cap.div_ceil(64);
        let owned_schema_cap = match &self.schemas {
            SchemaTable::Owned(schemas) => schemas.len(),
            SchemaTable::Shared(_) => 0,
        };
        let schema_bytes = (owned_schema_cap * std::mem::size_of::<Schema>()) as u64;
        let bitmap_materialized_bytes = if cap <= 64 {
            0
        } else {
            // Both `free_bits` and `nursery.old_bits` allocate `bitmap_words * 8` bytes when `cap > 64`.
            (2 * bitmap_words * std::mem::size_of::<u64>()) as u64
        };
        let worklist_materialized_bytes = if self.worklist.is_some() {
            (cap * std::mem::size_of::<u16>()) as u64
        } else {
            0
        };
        HeapTableBreakdown {
            slot_capacity: cap,
            struct_bytes: std::mem::size_of::<Self>() as u64,
            slot_table_bytes: (cap * std::mem::size_of::<Slot>()) as u64,
            bitmap_budget_bytes: (bitmap_words * std::mem::size_of::<u64>()) as u64,
            bitmap_materialized_bytes,
            worklist_budget_bytes: (cap * std::mem::size_of::<u16>()) as u64,
            worklist_materialized_bytes,
            schema_budget_bytes: schema_bytes,
            schema_materialized_bytes: schema_bytes,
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
