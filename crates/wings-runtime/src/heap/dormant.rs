use super::storage::{LARGE_OVERFLOW_COUNT, OverflowSlabKind};
use super::*;
use crate::aot_heap::{AotHeap, SharedAotLayouts};

const FLAG_EMPTY_TEXT: u8 = 1 << 0;
const FLAG_HIBERNATE_NEEDED: u8 = 1 << 1;
const FLAG_HAS_MAP: u8 = 1 << 2;
const FLAG_OVERFLOW_SMALL: u8 = 1 << 3;
const FLAG_OVERFLOW_FULL: u8 = 1 << 4;
const FLAG_OVERFLOW_LARGE: u8 = 1 << 5;

pub(crate) struct DormantHeap {
    words: Box<[u64]>,
    identity: u64,
    committed: u64,
    empty_list: u64,
    table_bytes: u32,
    collections: u32,
    minor_collections: u32,
    max_capacity: u32,
    free_hint: u8,
    old: u8,
    capacity: u8,
    map_flags: u8,
    flags: u8,
}

const _: () = assert!(size_of::<DormantHeap>() <= 64);

/// Shareable immutable template of a newly-initialized zero-argument actor heap.
/// Stored once per `SharedAotLayouts` so cold heap-bearing actors pay zero
/// per-actor heap allocations until their first message while keeping exact
/// prepaid quota accounting.
pub(crate) struct InitHeapTemplate {
    words: Box<[u64]>,
    committed: u64,
    empty_list: u64,
    table_bytes: u32,
    overflow_bytes: u32,
    free_hint: u8,
    old: u8,
    capacity: u8,
    map_flags: u8,
    flags: u8,
}

impl InitHeapTemplate {
    #[inline]
    pub(crate) fn committed(&self) -> u64 {
        self.committed
    }

    #[inline]
    pub(crate) fn min_capacity(&self) -> usize {
        usize::from(self.capacity)
    }

    #[inline]
    pub(crate) fn prepaid_bytes(&self) -> u64 {
        u64::from(self.table_bytes)
            + u64::from(self.overflow_bytes)
            + (size_of::<AotHeap>() - size_of::<RecordHeap>()) as u64
    }

    #[cfg(feature = "transfer-probe")]
    #[inline]
    pub(crate) fn retained_bytes(&self) -> u64 {
        size_of::<Self>() as u64 + (self.words.len() * size_of::<u64>()) as u64
    }

    pub(crate) fn from_dormant(dormant: &DormantHeap) -> Self {
        let overflow_bytes = if (dormant.flags & FLAG_OVERFLOW_SMALL) != 0 {
            super::storage::SMALL_OVERFLOW_BYTES as u32
        } else if (dormant.flags & FLAG_OVERFLOW_FULL) != 0 {
            super::storage::OVERFLOW_FIELD_BYTES as u32
        } else if (dormant.flags & FLAG_OVERFLOW_LARGE) != 0 {
            super::storage::LARGE_OVERFLOW_BYTES as u32
        } else {
            0
        };
        Self {
            words: dormant.words.clone(),
            committed: dormant.committed,
            empty_list: dormant.empty_list,
            table_bytes: dormant.table_bytes,
            overflow_bytes,
            free_hint: dormant.free_hint,
            old: dormant.old,
            capacity: dormant.capacity,
            map_flags: dormant.map_flags,
            flags: dormant.flags,
        }
    }

    pub(crate) fn materialize(
        &self,
        account: &ResourceAccount,
        layouts: &Arc<SharedAotLayouts>,
        max_capacity: usize,
    ) -> Result<(RecordHeap, ShadowRoots, u64, u64), &'static str> {
        let identity = next_identity().map_err(|_| "record heap identities exhausted")?;
        restore_from_parts(
            DormantParts {
                words: &self.words,
                identity,
                committed: self.committed,
                empty_list: self.empty_list,
                table_bytes: self.table_bytes,
                collections: 0,
                minor_collections: 0,
                max_capacity: max_capacity as u32,
                free_hint: self.free_hint,
                old: self.old,
                capacity: self.capacity,
                map_flags: self.map_flags,
                flags: self.flags,
            },
            account,
            layouts,
        )
    }
}

const OCCUPIED: u64 = 1 << 48;
const UNIQUE: u64 = 1 << 49;
const HAS_FIRST: u64 = 1 << 50;
const HAS_SECOND: u64 = 1 << 51;
const EXTRA_SHIFT: u32 = 52;

fn pack_slots(
    slots: &[Slot],
    overflow: Option<&[u64]>,
    account: &ResourceAccount,
) -> Option<(Box<[u64]>, Reservation)> {
    let mut words = [0u64; 8 * 3 + LARGE_OVERFLOW_COUNT];
    let mut end = slots.len();
    for (header, slot) in words[..slots.len()].iter_mut().zip(slots) {
        *header = u64::from(slot.generation);
        if slot.occupied {
            *header |= u64::from(slot.layout) << 32;
            let extra = match slot.extra {
                SlotExtraHandle::NONE => 0,
                handle if handle == SlotExtraHandle::buffer(0) => 1,
                handle if handle == SlotExtraHandle::map(0) => 2,
                handle => u64::from(handle.overflow_index()?) + 3,
            };
            if extra > (u64::MAX >> EXTRA_SHIFT) || slot.unique > 1 {
                return None;
            }
            *header |= OCCUPIED | (extra << EXTRA_SHIFT) | (u64::from(slot.unique) * UNIQUE);
        }
    }
    for (index, slot) in slots.iter().enumerate().filter(|(_, slot)| slot.occupied) {
        for (flag, value) in [HAS_FIRST, HAS_SECOND].into_iter().zip(slot.inline_fields) {
            if value != 0 {
                words[index] |= flag;
                words[end] = value;
                end += 1;
            }
        }
    }
    if let Some(ov) = overflow {
        words[end..end + ov.len()].copy_from_slice(ov);
        end += ov.len();
    }
    let bytes = end * size_of::<u64>();
    let active_bytes = size_of::<AotHeap>() + overflow.map_or(0, <[u64]>::len) * size_of::<u64>();
    if bytes + size_of::<DormantHeap>() > active_bytes {
        return None;
    }
    let scratch = account
        .reserve_bytes((size_of::<DormantHeap>() + bytes) as u64)
        .ok()?;
    let mut packed = allocate_array(end, 0).ok()?;
    packed.copy_from_slice(&words[..end]);
    Some((packed, scratch))
}

fn unpack_slots(
    words: &[u64],
    capacity: usize,
    overflow_len: usize,
) -> Result<(Box<[Slot]>, &[u64]), &'static str> {
    if words.len() < capacity + overflow_len {
        return Err("invalid dormant heap");
    }
    let (slot_words, ov_words) = words.split_at(words.len() - overflow_len);
    let mut slots =
        allocate_array(capacity, Slot::empty()).map_err(|_| "cannot restore heap slots")?;
    let mut values = slot_words[capacity..].iter();
    for (slot, &header) in slots.iter_mut().zip(slot_words) {
        slot.generation = header as u32;
        slot.layout = (header >> 32) as u16;
        slot.occupied = header & OCCUPIED != 0;
        slot.unique = u8::from(header & UNIQUE != 0);
        slot.extra = match (header >> EXTRA_SHIFT) as u32 {
            0 => SlotExtraHandle::NONE,
            1 => SlotExtraHandle::buffer(0),
            2 => SlotExtraHandle::map(0),
            index => SlotExtraHandle::overflow(index - 3),
        };
        if !slot.occupied {
            slot.poison_if_checked();
            continue;
        }
        for (flag, field) in [HAS_FIRST, HAS_SECOND]
            .into_iter()
            .zip(&mut slot.inline_fields)
        {
            if header & flag != 0 {
                *field = *values.next().ok_or("invalid dormant heap")?;
            }
        }
    }
    Ok((slots, ov_words))
}

struct DormantParts<'a> {
    words: &'a [u64],
    identity: u64,
    committed: u64,
    empty_list: u64,
    table_bytes: u32,
    collections: u32,
    minor_collections: u32,
    max_capacity: u32,
    free_hint: u8,
    old: u8,
    capacity: u8,
    map_flags: u8,
    flags: u8,
}

fn restore_from_parts(
    parts: DormantParts<'_>,
    account: &ResourceAccount,
    layouts: &Arc<SharedAotLayouts>,
) -> Result<(RecordHeap, ShadowRoots, u64, u64), &'static str> {
    let DormantParts {
        words,
        identity,
        committed,
        empty_list,
        table_bytes,
        collections,
        minor_collections,
        max_capacity,
        free_hint,
        old,
        capacity,
        map_flags,
        flags,
    } = parts;
    let cap = usize::from(capacity);
    let overflow_len = if (flags & FLAG_OVERFLOW_SMALL) != 0 {
        2
    } else if (flags & FLAG_OVERFLOW_FULL) != 0 {
        6
    } else if (flags & FLAG_OVERFLOW_LARGE) != 0 {
        LARGE_OVERFLOW_COUNT
    } else {
        0
    };
    let (slots, ov_words) = unpack_slots(words, cap, overflow_len)?;
    let overflow = if (flags & FLAG_OVERFLOW_SMALL) != 0 {
        OverflowStorage::from_small_slice(ov_words)?
    } else if (flags & FLAG_OVERFLOW_FULL) != 0 {
        OverflowStorage::from_full_slice(ov_words)?
    } else if (flags & FLAG_OVERFLOW_LARGE) != 0 {
        OverflowStorage::from_large_slice(ov_words)?
    } else {
        OverflowStorage::EMPTY
    };
    let mut free_bits = FreeBits::new_all_free(cap).expect("inline free bits");
    let mut nursery = nursery::Nursery::new(cap).expect("inline nursery");
    nursery.promote_word(cap, 0, u64::from(old));
    let mut allocated = 0;
    for (index, slot) in slots.iter().enumerate() {
        if slot.occupied {
            free_bits.as_mut_slice(cap)[0] &= !(1 << index);
            allocated += 1;
        }
    }
    let heap = RecordHeap {
        identity,
        slots,
        free_bits,
        nursery,
        schemas: SchemaTable::Shared(Arc::clone(layouts)),
        worklist: None,
        overflow,
        buffers: if (flags & FLAG_EMPTY_TEXT) != 0 {
            BufferStorage::One(StoredBuffer {
                storage: ByteStorage::Owned(Vec::new()),
                charged_bytes: 0,
            })
        } else {
            BufferStorage::Empty
        },
        spare_buffers: None,
        maps: if (flags & FLAG_HAS_MAP) != 0 {
            MapStorage::One(StoredMap::empty(map_flags))
        } else {
            MapStorage::Empty
        },
        account: account.clone(),
        table_charged_bytes: table_bytes,
        buffer_bytes: 0,
        map_bytes: 0,
        collections,
        minor_collections,
        min_capacity_m1: (max_capacity.min(2).min(u32::from(capacity)) - 1) as u16,
        max_capacity_m1: (max_capacity - 1) as u16,
        allocated,
        retired: 0,
        free_hint: u32::from(free_hint),
        layout_count: layouts.schemas.len() as u8,
        shrink_deferrals: 0,
        shrink_backoff: RecordHeap::ACTIVE_SHRINK_BASE_DEFERRALS,
        flags: RecordHeap::FLAG_WRAP_GENERATIONS
            | if (flags & FLAG_HIBERNATE_NEEDED) != 0 {
                RecordHeap::FLAG_HIBERNATE_NEEDED
            } else {
                0
            },
    };
    let roots = ShadowRoots::prepaid_state_root(&heap);
    Ok((heap, roots, committed, empty_list))
}

impl Drop for DormantHeap {
    fn drop(&mut self) {
        debug_assert_eq!(
            self.table_bytes, 0,
            "DormantHeap dropped without refunding prepaid bytes via release()"
        );
    }
}

impl RecordHeap {
    pub(crate) fn is_parked(&self) -> bool {
        self.slots.is_empty()
    }

    pub(crate) fn park(
        &mut self,
        roots: &mut ShadowRoots,
        committed: u64,
        empty_list: u64,
    ) -> Option<Box<DormantHeap>> {
        let SchemaTable::Shared(_) = &self.schemas else {
            return None;
        };
        if self.slots.len() > 8
            || self.retired != 0
            || self.min_capacity() != self.max_capacity().min(2)
            || self.spare_buffers.is_some()
            || self.worklist.is_some()
            || !self.wrap_generations()
            || !roots.is_empty()
            || roots.capacity != 1
            || self.buffer_bytes != 0
            || self.map_bytes != 0
        {
            return None;
        }
        let (has_map, map_flags) = match &self.maps {
            MapStorage::Empty => (false, 0),
            MapStorage::One(map) if map.root.is_none() => (true, map.ref_flags()),
            _ => return None,
        };
        let empty_text = match &self.buffers {
            BufferStorage::Empty => false,
            BufferStorage::One(buffer)
                if buffer.is_owned_with_capacity(0)
                    && self
                        .slots
                        .iter()
                        .any(|slot| slot.occupied && slot.layout == STRING_LAYOUT) =>
            {
                true
            }
            _ => return None,
        };
        let (ov_slice, ov_flag) = match self.overflow.inline_single_slice() {
            Some(None) => (None, 0),
            Some(Some((slice, OverflowSlabKind::Small))) => (Some(slice), FLAG_OVERFLOW_SMALL),
            Some(Some((slice, OverflowSlabKind::Full))) => (Some(slice), FLAG_OVERFLOW_FULL),
            Some(Some((slice, OverflowSlabKind::Large))) => (Some(slice), FLAG_OVERFLOW_LARGE),
            None => return None,
        };
        let (words, _scratch) = pack_slots(&self.slots, ov_slice, &self.account)?;
        let mut flags = ov_flag;
        if empty_text {
            flags |= FLAG_EMPTY_TEXT;
        }
        if self.hibernate_needed() {
            flags |= FLAG_HIBERNATE_NEEDED;
        }
        if has_map {
            flags |= FLAG_HAS_MAP;
        }
        let mut parked = try_box(DormantHeap {
            words,
            identity: self.identity,
            committed,
            empty_list,
            table_bytes: 0,
            collections: self.collections,
            minor_collections: self.minor_collections,
            max_capacity: self.max_capacity() as u32,
            free_hint: self.free_hint.min(self.slots.len() as u32) as u8,
            old: self.nursery.word(self.slots.len(), 0) as u8,
            capacity: self.slots.len() as u8,
            map_flags,
            flags,
        })
        .ok()?;
        self.slots = Box::default();
        self.overflow = OverflowStorage::EMPTY;
        parked.table_bytes = std::mem::take(&mut self.table_charged_bytes);
        roots.charged_bytes = 0;
        Some(parked)
    }
}

impl DormantHeap {
    #[cfg(feature = "transfer-probe")]
    pub(crate) fn retained_bytes(&self) -> u64 {
        size_of::<Self>() as u64 + (self.words.len() * size_of::<u64>()) as u64
    }

    #[cfg(feature = "transfer-probe")]
    pub(crate) fn charged_bytes(&self) -> u64 {
        if self.table_bytes == 0 {
            return 0;
        }
        let overflow_bytes = if (self.flags & FLAG_OVERFLOW_SMALL) != 0 {
            super::storage::SMALL_OVERFLOW_BYTES
        } else if (self.flags & FLAG_OVERFLOW_FULL) != 0 {
            super::storage::OVERFLOW_FIELD_BYTES
        } else if (self.flags & FLAG_OVERFLOW_LARGE) != 0 {
            super::storage::LARGE_OVERFLOW_BYTES
        } else {
            0
        };
        u64::from(self.table_bytes)
            + overflow_bytes
            + (size_of::<AotHeap>() - size_of::<RecordHeap>()) as u64
    }

    pub(crate) fn disarm_refund(&mut self) {
        self.table_bytes = 0;
    }

    pub(crate) fn release(&mut self, account: &ResourceAccount) {
        if self.table_bytes != 0 {
            let overflow_bytes = if (self.flags & FLAG_OVERFLOW_SMALL) != 0 {
                super::storage::SMALL_OVERFLOW_BYTES
            } else if (self.flags & FLAG_OVERFLOW_FULL) != 0 {
                super::storage::OVERFLOW_FIELD_BYTES
            } else if (self.flags & FLAG_OVERFLOW_LARGE) != 0 {
                super::storage::LARGE_OVERFLOW_BYTES
            } else {
                0
            };
            account.refund_bytes(
                u64::from(std::mem::take(&mut self.table_bytes))
                    + overflow_bytes
                    + (size_of::<AotHeap>() - size_of::<RecordHeap>()) as u64,
            );
        }
    }

    pub(crate) fn restore(
        &mut self,
        account: &ResourceAccount,
        layouts: &Arc<SharedAotLayouts>,
    ) -> Result<(RecordHeap, ShadowRoots, u64, u64), &'static str> {
        let restored = restore_from_parts(
            DormantParts {
                words: &self.words,
                identity: self.identity,
                committed: self.committed,
                empty_list: self.empty_list,
                table_bytes: self.table_bytes,
                collections: self.collections,
                minor_collections: self.minor_collections,
                max_capacity: self.max_capacity,
                free_hint: self.free_hint,
                old: self.old,
                capacity: self.capacity,
                map_flags: self.map_flags,
                flags: self.flags,
            },
            account,
            layouts,
        )?;
        self.table_bytes = 0;
        self.words = Box::default();
        Ok(restored)
    }
}
