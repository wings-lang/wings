use super::*;
use crate::aot_heap::{AotHeap, SharedAotLayouts};

pub(crate) struct DormantHeap {
    words: Box<[u64]>,
    account: ResourceAccount,
    layouts: Arc<SharedAotLayouts>,
    overflow: OverflowStorage,
    identity: u64,
    committed: u64,
    empty_list: u64,
    table_bytes: u32,
    collections: u32,
    minor_collections: u32,
    max_capacity: u16,
    free_hint: u16,
    old: u8,
    capacity: u8,
    map: Option<u8>,
    empty_text: bool,
    hibernate_needed: bool,
}

const _: () = assert!(size_of::<DormantHeap>() <= 96);

const OCCUPIED: u64 = 1 << 48;
const UNIQUE: u64 = 1 << 49;
const HAS_FIRST: u64 = 1 << 50;
const HAS_SECOND: u64 = 1 << 51;
const EXTRA_SHIFT: u32 = 52;

fn pack_slots(slots: &[Slot], account: &ResourceAccount) -> Option<(Box<[u64]>, Reservation)> {
    let mut words = [0u64; 8 * 3];
    let mut end = slots.len();
    for (header, slot) in words[..slots.len()].iter_mut().zip(slots) {
        *header = u64::from(slot.generation) | (u64::from(slot.layout) << 32);
        if slot.occupied {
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
    let bytes = end * size_of::<u64>();
    if bytes + size_of::<DormantHeap>() > size_of::<AotHeap>() {
        return None;
    }
    let scratch = account
        .reserve_bytes((size_of::<DormantHeap>() + bytes) as u64)
        .ok()?;
    let mut packed = allocate_array(end, 0).ok()?;
    packed.copy_from_slice(&words[..end]);
    Some((packed, scratch))
}

fn unpack_slots(words: &[u64], capacity: usize) -> Result<Box<[Slot]>, &'static str> {
    let mut slots =
        allocate_array(capacity, Slot::empty()).map_err(|_| "cannot restore heap slots")?;
    let mut values = words[capacity..].iter();
    for (slot, &header) in slots.iter_mut().zip(words) {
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
        for (flag, field) in [HAS_FIRST, HAS_SECOND]
            .into_iter()
            .zip(&mut slot.inline_fields)
        {
            if header & flag != 0 {
                *field = *values.next().ok_or("invalid dormant heap")?;
            }
        }
    }
    Ok(slots)
}

impl Drop for DormantHeap {
    fn drop(&mut self) {
        if self.table_bytes != 0 {
            self.account.refund_bytes(
                u64::from(self.table_bytes)
                    + self.overflow.charged_bytes()
                    + (size_of::<AotHeap>() - size_of::<RecordHeap>()) as u64,
            );
        }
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
        let SchemaTable::Shared(layouts) = &self.schemas else {
            return None;
        };
        if self.slots.len() > 8
            || self.retired != 0
            || self.min_capacity != self.max_capacity.min(2)
            || self.spare_buffers.is_some()
            || self.worklist.is_some()
            || !self.wrap_generations
            || !roots.is_empty()
            || roots.capacity != 1
            || self.buffer_bytes != 0
            || self.map_bytes != 0
        {
            return None;
        }
        let map = match &self.maps {
            MapStorage::Empty => None,
            MapStorage::One(map) if map.root.is_none() => Some(map.flags),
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
        let (words, _scratch) = pack_slots(&self.slots, &self.account)?;
        let mut parked = try_box(DormantHeap {
            words,
            capacity: self.slots.len() as u8,
            account: self.account.clone(),
            layouts: layouts.clone(),
            overflow: OverflowStorage::EMPTY,
            identity: self.identity,
            committed,
            empty_list,
            table_bytes: 0,
            collections: self.collections,
            minor_collections: self.minor_collections,
            max_capacity: self.max_capacity,
            free_hint: self.free_hint,
            old: self.nursery.word(self.slots.len(), 0) as u8,
            map,
            empty_text,
            hibernate_needed: self.hibernate_needed,
        })
        .ok()?;
        self.slots = Box::default();
        parked.overflow = std::mem::replace(&mut self.overflow, OverflowStorage::EMPTY);
        parked.table_bytes = std::mem::take(&mut self.table_charged_bytes);
        roots.charged_bytes = 0;
        Some(parked)
    }
}

impl DormantHeap {
    pub(crate) fn restore(&mut self) -> Result<(RecordHeap, ShadowRoots, u64, u64), &'static str> {
        let capacity = usize::from(self.capacity);
        if self.words.len() < capacity {
            return Err("invalid dormant heap");
        }
        let slots = unpack_slots(&self.words, capacity)?;
        self.words = Box::default();
        let mut free_bits = FreeBits::new_all_free(capacity).expect("inline free bits");
        let mut nursery = nursery::Nursery::new(capacity).expect("inline nursery");
        nursery.promote_word(capacity, 0, u64::from(self.old));
        let mut allocated = 0;
        for (index, slot) in slots.iter().enumerate() {
            if slot.occupied {
                free_bits.as_mut_slice(capacity)[0] &= !(1 << index);
                allocated += 1;
            }
        }
        let heap = RecordHeap {
            identity: self.identity,
            slots,
            free_bits,
            nursery,
            schemas: SchemaTable::Shared(self.layouts.clone()),
            worklist: None,
            overflow: std::mem::replace(&mut self.overflow, OverflowStorage::EMPTY),
            buffers: if self.empty_text {
                BufferStorage::One(StoredBuffer {
                    storage: ByteStorage::Owned(Vec::new()),
                    charged_bytes: 0,
                })
            } else {
                BufferStorage::Empty
            },
            spare_buffers: None,
            maps: self.map.map_or(MapStorage::Empty, |flags| {
                MapStorage::One(StoredMap::empty(flags))
            }),
            account: self.account.clone(),
            table_charged_bytes: std::mem::take(&mut self.table_bytes),
            buffer_bytes: 0,
            map_bytes: 0,
            collections: self.collections,
            minor_collections: self.minor_collections,
            layout_count: self.layouts.schemas.len() as u16,
            min_capacity: self.max_capacity.min(2),
            max_capacity: self.max_capacity,
            allocated,
            retired: 0,
            free_hint: self.free_hint,
            hibernate_needed: self.hibernate_needed,
            wrap_generations: true,
        };
        let roots = ShadowRoots::prepaid_state_root(&heap);
        Ok((heap, roots, self.committed, self.empty_list))
    }
}
