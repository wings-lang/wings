mod buffer_storage;
mod byte_view;
mod bytes_ops;
mod charge;
pub use charge::{HeapChargeBreakdown, HeapTableBreakdown};
mod compact;
mod dormant;
pub(crate) use dormant::{DormantHeap, InitHeapTemplate};
mod free_bits;
mod gc;
#[cfg(test)]
mod gc_tests;
pub(crate) mod map;
mod map_insert;
mod map_node;
#[cfg(feature = "transfer-probe")]
pub(crate) mod map_probe;
mod map_reaper;
pub(crate) use map::HamtNodeRef;
pub(crate) use map_reaper::{HamtReaper, ReaperScope};
mod map_remove;
mod map_storage;
mod map_traverse;
mod nursery;
mod oom_reserve;
mod ops;
mod roots;
mod shared_bytes;
#[cfg(test)]
pub(crate) use shared_bytes::BYTE_WORK_CHUNK_BYTES;
pub(crate) use shared_bytes::{BYTE_WORK_CHUNK_STEPS, SharedBytes};
mod storage;
pub use storage::OverflowSnapshot;
pub(crate) use storage::try_box;
#[cfg(feature = "transfer-probe")]
pub use {
    map_probe::{MapProbeStats, map_probe_stats},
    slot_probe::{HeapSlotProbeStats, heap_slot_probe_stats, slot_probe_layout_label},
    spare_probe::{
        SPARE_BUFFER_BUCKET_LABELS, SPARE_BUFFER_BUCKETS, SpareBufferProbeStats,
        spare_buffer_probe_stats,
    },
    storage::{OverflowProbeStats, overflow_probe_stats},
};
#[cfg(test)]
mod charge_tests;
#[cfg(test)]
mod free_hint_tests;
#[cfg(test)]
mod large_heap_tests;
#[cfg(test)]
mod map_layout_tests;
#[cfg(test)]
#[cfg(feature = "transfer-probe")]
mod map_probe_tests;
#[cfg(test)]
mod map_shapes_tests;
#[cfg(test)]
mod overflow_probe_tests;
#[cfg(feature = "transfer-probe")]
pub(crate) mod slot_probe;
#[cfg(all(test, feature = "transfer-probe"))]
mod slot_probe_tests;
#[cfg(feature = "transfer-probe")]
pub(crate) mod spare_probe;
mod string_in_place;
mod torture;
#[cfg(test)]
pub(crate) use torture::GcTortureGuard;
pub(crate) use torture::{
    GcActiveGuard, poisoning_enabled, torture_enabled, torture_should_collect,
};
#[cfg(test)]
mod tests;
#[cfg(test)]
mod torture_tests;

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::{Reservation, ResourceAccount, ResourceLevel, Resources};
use buffer_storage::BufferStorage;
pub(crate) use byte_view::{
    ByteStorage, decode_int_slice_all, decode_int_slice_at, encode_int_slice,
};
pub(crate) use bytes_ops::ShareBufferState;
use free_bits::{FreeBits, StoredBuffer};
#[cfg(any(test, feature = "transfer-probe"))]
pub(crate) use map_storage::InplaceOutcome;
use map_storage::MapStorage;
pub(crate) use map_storage::{PreparedMap, StoredMap};
#[cfg(test)]
use storage::OVERFLOW_FIELD_BYTES;
use storage::{OverflowStorage, SlotExtraHandle, allocate_array};

const MAX_FIELDS: usize = wings_abi::MAX_RECORD_FIELDS;
const INLINE_RECORD_FIELDS: usize = 2;
pub const MAX_RECORDS: usize = 65_536;
const MAX_LAYOUTS: usize = 128;
const MAX_ROOTS: usize = 64;
const WORK_CHUNK: usize = 16;
const SPARE_BUFFER_SLOTS: usize = 4;
const BYTES_LAYOUT: u16 = wings_abi::HEAP_LAYOUT_BYTES;
const STRING_LAYOUT: u16 = wings_abi::HEAP_LAYOUT_STRING;
pub(crate) const MAP_LAYOUT: u16 = wings_abi::HEAP_LAYOUT_MAP;
pub(crate) const INT_SLICE_LAYOUT: u16 = wings_abi::HEAP_LAYOUT_INT_SLICE;
pub(crate) const MAX_BYTES: usize = 4 << 20;
pub(crate) const MAX_LITERAL_BYTES: usize = 65536;
pub(crate) const SHARED_BYTES_THRESHOLD: usize = 256;
pub(crate) const SHARED_INT_LIST_THRESHOLD: usize = 4;
static NEXT_HEAP: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldType {
    Int,
    Bool,
    Unit,
    Ref,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapRef {
    heap: u64,
    slot: u32,
    generation: u32,
}

impl HeapRef {
    pub(crate) fn encoded(self) -> u64 {
        (u64::from(self.generation) << 32) | u64::from(self.slot)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordLayout {
    heap: u64,
    index: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordValue {
    Int(i64),
    Bool(bool),
    Unit,
    Ref(HeapRef),
}

#[derive(Clone, Copy)]
pub(crate) struct Schema {
    pub(crate) fields: [FieldType; MAX_FIELDS],
    pub(crate) count: usize,
}

/// Compact schema table (16 B instead of 24 B): either a shared thin `Arc`
/// across all actors of a module or an owned `Box<[Schema]>` for standalone
/// `RecordHeap::new` tests.
enum SchemaTable {
    Owned(Box<[Schema]>),
    Shared(Arc<crate::aot_heap::SharedAotLayouts>),
}

const _: () = assert!(std::mem::size_of::<SchemaTable>() <= 16);

impl SchemaTable {
    #[inline]
    fn as_slice(&self) -> &[Schema] {
        match self {
            Self::Owned(schemas) => schemas,
            Self::Shared(table) => &table.schemas,
        }
    }

    #[inline]
    fn owned_len(&self) -> usize {
        match self {
            Self::Owned(schemas) => schemas.len(),
            Self::Shared(_) => 0,
        }
    }
}

impl std::ops::Index<usize> for SchemaTable {
    type Output = Schema;

    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        &self.as_slice()[index]
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Slot {
    inline_fields: [u64; INLINE_RECORD_FIELDS],
    extra: SlotExtraHandle,
    generation: u32,
    layout: u16,
    occupied: bool,
    unique: u8,
}

const _: () = {
    assert!(std::mem::size_of::<Slot>() == wings_abi::HEAP_SLOT_BYTES as usize);
    assert!(
        std::mem::offset_of!(Slot, inline_fields) == wings_abi::HEAP_SLOT_INLINE_OFFSET as usize
    );
    assert!(INLINE_RECORD_FIELDS == wings_abi::HEAP_SLOT_INLINE_FIELDS);
    assert!(std::mem::offset_of!(Slot, extra) == wings_abi::HEAP_SLOT_EXTRA_KIND_OFFSET as usize);
    assert!(
        std::mem::offset_of!(Slot, generation) == wings_abi::HEAP_SLOT_GENERATION_OFFSET as usize
    );
    assert!(std::mem::offset_of!(Slot, layout) == wings_abi::HEAP_SLOT_LAYOUT_OFFSET as usize);
    assert!(std::mem::offset_of!(Slot, occupied) == wings_abi::HEAP_SLOT_OCCUPIED_OFFSET as usize);
    assert!(std::mem::offset_of!(Slot, unique) == wings_abi::HEAP_SLOT_UNIQUE_OFFSET as usize);
};

impl Slot {
    fn empty() -> Self {
        Self {
            inline_fields: [0; INLINE_RECORD_FIELDS],
            extra: SlotExtraHandle::NONE,
            generation: 1,
            layout: 0,
            occupied: false,
            unique: 0,
        }
    }
}

#[inline]
pub(super) fn advance_generation(generation: u32, wrap: bool) -> u32 {
    match generation.checked_add(1) {
        Some(next) => next,
        None if wrap => 1,
        None => 0,
    }
}

pub(crate) enum SlotAlloc<T> {
    Done(T),
    Yield,
    NeedGc,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeapStats {
    pub capacity: usize,
    pub allocated: usize,
    pub retired: usize,
    pub layouts: usize,
    pub collections: u64,
    pub charged_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollectionStats {
    pub before: usize,
    pub retained: usize,
    pub reclaimed: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ByteStateSnapshot {
    pub length: usize,
    pub prefix: [u8; 32],
}

pub struct RecordHeap {
    identity: u64,
    slots: Box<[Slot]>,
    free_bits: FreeBits,
    nursery: nursery::Nursery,
    schemas: SchemaTable,
    /// Compact worklist pointer (`len == slots.len()`, allocated lazily on GC).
    worklist: Option<std::ptr::NonNull<u32>>,
    overflow: OverflowStorage,
    buffers: BufferStorage,
    #[allow(clippy::box_collection)]
    spare_buffers: Option<Box<Vec<StoredBuffer>>>,
    maps: MapStorage,
    pub(crate) account: ResourceAccount,
    table_charged_bytes: u32,
    buffer_bytes: u32,
    map_bytes: u32,
    collections: u32,
    minor_collections: u32,
    min_capacity_m1: u16,
    max_capacity_m1: u16,
    allocated: u32,
    retired: u32,
    free_hint: u32,
    layout_count: u8,
    shrink_deferrals: u8,
    shrink_backoff: u8,
    flags: u8,
}

const _: () = assert!(std::mem::size_of::<RecordHeap>() <= 184);

// SAFETY: `RecordHeap` exclusively owns `worklist` (and all backing storage)
// and never exposes interior mutability through `&self`.
unsafe impl Send for RecordHeap {}
// SAFETY: Shared `&RecordHeap` methods never mutate `worklist` or any raw pointer.
unsafe impl Sync for RecordHeap {}

impl Drop for RecordHeap {
    fn drop(&mut self) {
        let cap = self.slots.len();
        self.drop_worklist();
        self.free_bits.release(cap);
        self.nursery.release(cap);
        let breakdown = self.charge_breakdown();
        let non_map_total = breakdown.table_charged_bytes
            + breakdown.overflow_charged_bytes
            + breakdown.buffer_charged_bytes
            + breakdown.spare_buffer_charged_bytes;
        self.overflow = OverflowStorage::EMPTY;
        self.account.refund_bytes(non_map_total);
        let map_roots = self.maps.take_all_roots_for_drop();
        if !map_roots.is_empty() {
            map::release_nodes_bounded_for_drop(map_roots, map::MAP_RELEASE_CHUNK);
        }
        self.map_bytes = 0;
    }
}

pub(crate) struct ByteBuffer {
    pub(crate) storage: ByteStorage,
    heap: u64,
    _charge: Reservation,
}

pub struct ShadowRoots {
    heap: u64,
    slots: roots::RootSlots,
    account: ResourceAccount,
    charged_bytes: u32,
    count: u8,
    capacity: u8,
    min_capacity: u8,
    max_capacity: u8,
}

const _: () = assert!(std::mem::size_of::<ShadowRoots>() == 32);

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RootReplaceError {
    Capacity,
    Quota,
}

pub struct RootFrame<'roots> {
    roots: &'roots mut ShadowRoots,
    base: usize,
}

const INLINE_WORKLIST_CAP: usize = 64;

pub(crate) struct Collection {
    minor: bool,
    phase: CollectionPhase,
    cursor: usize,
    pending: usize,
    before: usize,
    retained: usize,
    reclaimed: usize,
    mark_bits: oom_reserve::MarkBits,
    inline_worklist: [u32; INLINE_WORKLIST_CAP],
    emergency_worklist: Option<oom_reserve::EmergencyWorklistGuard>,
    worklist_overflowed: bool,
    rescan_found: bool,
    map_trace: Option<(u32, usize)>,
}

#[cfg(test)]
impl Collection {
    pub(super) fn marked_count(&self) -> usize {
        self.mark_bits
            .as_slice()
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CollectionPhase {
    Roots,
    Trace,
    Rescan,
    Sweep,
}

impl RecordHeap {
    pub(crate) fn import_reference(&self, encoded: u64) -> Result<HeapRef, String> {
        let reference = self.decode_reference(encoded);
        self.validate(reference)?;
        Ok(reference)
    }

    fn external_bitmap_budget_bytes(capacity: usize) -> usize {
        if capacity <= 64 {
            0
        } else {
            // `free_bits` and `nursery.old_bits` spill to heap allocations once
            // capacity > 64; heaps above `INLINE_MARK_SLOTS` also pre-account for
            // the GC mark bitmap so collection never escapes admission.
            let bitmaps = if capacity > oom_reserve::INLINE_MARK_SLOTS {
                3
            } else {
                2
            };
            bitmaps * capacity.div_ceil(64) * std::mem::size_of::<u64>()
        }
    }

    fn external_bitmap_materialized_bytes(capacity: usize) -> usize {
        if capacity <= 64 {
            0
        } else {
            2 * capacity.div_ceil(64) * std::mem::size_of::<u64>()
        }
    }

    fn table_bytes(capacity: usize, layout_capacity: usize) -> usize {
        std::mem::size_of::<Self>()
            + capacity * (std::mem::size_of::<Slot>() + std::mem::size_of::<u32>())
            + Self::external_bitmap_budget_bytes(capacity)
            + layout_capacity * std::mem::size_of::<Schema>()
    }

    pub fn new(
        account: &ResourceAccount,
        capacity: usize,
        layout_capacity: usize,
    ) -> Result<Self, String> {
        Self::new_elastic(account, capacity, capacity, layout_capacity)
    }

    pub fn new_elastic(
        account: &ResourceAccount,
        initial_capacity: usize,
        max_capacity: usize,
        layout_capacity: usize,
    ) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process {
            return Err("record heap requires a process resource account".into());
        }
        if !(1..=MAX_RECORDS).contains(&initial_capacity)
            || !(initial_capacity..=MAX_RECORDS).contains(&max_capacity)
            || !(1..=MAX_LAYOUTS).contains(&layout_capacity)
        {
            return Err(format!(
                "record heap requires 1..={MAX_RECORDS} records and 1..={MAX_LAYOUTS} layouts"
            ));
        }
        let capacity = initial_capacity;
        let bytes = Self::table_bytes(capacity, layout_capacity);
        let charge = account.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let identity = next_identity()?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|error| error.to_string())?;
        if slots.capacity() != capacity {
            return Err("allocator changed record slot capacity".into());
        }
        slots.resize_with(capacity, Slot::empty);
        let mut free_bits = FreeBits::new_all_free(capacity)?;
        let schemas = match allocate_array(
            layout_capacity,
            Schema {
                fields: [FieldType::Unit; MAX_FIELDS],
                count: 0,
            },
        ) {
            Ok(s) => s,
            Err(err) => {
                free_bits.release(capacity);
                return Err(err);
            }
        };
        let nursery = match nursery::Nursery::new(capacity) {
            Ok(n) => n,
            Err(err) => {
                free_bits.release(capacity);
                return Err(err);
            }
        };
        Ok(Self {
            identity,
            slots: slots.into_boxed_slice(),
            free_bits,
            nursery,
            schemas: SchemaTable::Owned(schemas),
            worklist: None,
            overflow: OverflowStorage::EMPTY,
            buffers: BufferStorage::Empty,
            spare_buffers: None,
            maps: MapStorage::Empty,
            account: account.clone(),
            table_charged_bytes: u32::try_from(charge.into_raw_bytes())
                .expect("record heap table bytes fits in u32"),
            buffer_bytes: 0,
            map_bytes: 0,
            collections: 0,
            minor_collections: 0,
            min_capacity_m1: (initial_capacity - 1) as u16,
            max_capacity_m1: (max_capacity - 1) as u16,
            allocated: 0,
            retired: 0,
            free_hint: 0,
            layout_count: 0,
            shrink_deferrals: 0,
            shrink_backoff: Self::ACTIVE_SHRINK_BASE_DEFERRALS,
            flags: 0,
        })
    }

    pub(crate) fn shared_layouts(&self) -> &crate::aot_heap::SharedAotLayouts {
        match &self.schemas {
            SchemaTable::Shared(layouts) => layouts,
            SchemaTable::Owned(_) => unreachable!("AOT heaps use shared layouts"),
        }
    }

    #[cfg(test)]
    pub(crate) fn shared_layouts_arc(&self) -> Arc<crate::aot_heap::SharedAotLayouts> {
        match &self.schemas {
            SchemaTable::Shared(layouts) => Arc::clone(layouts),
            SchemaTable::Owned(_) => unreachable!("AOT heaps use shared layouts"),
        }
    }

    pub(crate) fn new_elastic_shared(
        account: &ResourceAccount,
        initial_capacity: usize,
        max_capacity: usize,
        layouts: Arc<crate::aot_heap::SharedAotLayouts>,
    ) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process {
            return Err("record heap requires a process resource account".into());
        }
        if !(1..=MAX_RECORDS).contains(&initial_capacity)
            || !(initial_capacity..=MAX_RECORDS).contains(&max_capacity)
            || !(1..=MAX_LAYOUTS).contains(&layouts.schemas.len())
        {
            return Err(format!(
                "record heap requires 1..={MAX_RECORDS} records and 1..={MAX_LAYOUTS} layouts"
            ));
        }
        let capacity = initial_capacity;
        let bytes = Self::table_bytes(capacity, 0);
        let charge = account.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let identity = next_identity()?;
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(capacity)
            .map_err(|error| error.to_string())?;
        if slots.capacity() != capacity {
            return Err("allocator changed record slot capacity".into());
        }
        slots.resize_with(capacity, Slot::empty);
        let mut free_bits = FreeBits::new_all_free(capacity)?;
        let nursery = match nursery::Nursery::new(capacity) {
            Ok(n) => n,
            Err(err) => {
                free_bits.release(capacity);
                return Err(err);
            }
        };
        let layout_count = layouts.schemas.len() as u8;
        Ok(Self {
            identity,
            slots: slots.into_boxed_slice(),
            free_bits,
            nursery,
            schemas: SchemaTable::Shared(layouts),
            worklist: None,
            overflow: OverflowStorage::EMPTY,
            buffers: BufferStorage::Empty,
            spare_buffers: None,
            maps: MapStorage::Empty,
            account: account.clone(),
            table_charged_bytes: u32::try_from(charge.into_raw_bytes())
                .expect("record heap table bytes fits in u32"),
            buffer_bytes: 0,
            map_bytes: 0,
            collections: 0,
            minor_collections: 0,
            min_capacity_m1: (initial_capacity - 1) as u16,
            max_capacity_m1: (max_capacity - 1) as u16,
            allocated: 0,
            retired: 0,
            free_hint: 0,
            layout_count,
            shrink_deferrals: 0,
            shrink_backoff: Self::ACTIVE_SHRINK_BASE_DEFERRALS,
            flags: Self::FLAG_WRAP_GENERATIONS,
        })
    }

    #[cfg(test)]
    pub(crate) fn set_slot_generation(&mut self, index: usize, generation: u32) {
        self.slots[index].generation = generation;
    }

    #[inline]
    pub(crate) fn identity(&self) -> u64 {
        self.identity
    }

    #[inline]
    pub(crate) fn layout_for_index(&self, index: u16) -> RecordLayout {
        RecordLayout {
            heap: self.identity,
            index,
        }
    }
}

fn next_identity() -> Result<u64, String> {
    let mut identity = NEXT_HEAP.load(Ordering::Relaxed);
    loop {
        let next = identity
            .checked_add(1)
            .ok_or("record heap identities exhausted")?;
        match NEXT_HEAP.compare_exchange_weak(identity, next, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => return Ok(identity),
            Err(current) => identity = current,
        }
    }
}
