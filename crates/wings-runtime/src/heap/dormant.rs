use super::*;
use crate::aot_heap::{AotHeap, SharedAotLayouts};

pub(crate) struct DormantHeap {
    slots: Box<[Slot]>,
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
    map: Option<u8>,
    empty_text: bool,
    hibernate_needed: bool,
}

const _: () = assert!(size_of::<DormantHeap>() <= 96);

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
        let mut parked = try_box(DormantHeap {
            slots: Box::default(),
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
        parked.slots = std::mem::take(&mut self.slots);
        parked.overflow = std::mem::replace(&mut self.overflow, OverflowStorage::EMPTY);
        parked.table_bytes = std::mem::take(&mut self.table_charged_bytes);
        roots.charged_bytes = 0;
        Some(parked)
    }
}

impl DormantHeap {
    pub(crate) fn restore(&mut self) -> (RecordHeap, ShadowRoots, u64, u64) {
        let capacity = self.slots.len();
        let mut free_bits = FreeBits::new_all_free(capacity).expect("inline free bits");
        let mut nursery = nursery::Nursery::new(capacity).expect("inline nursery");
        nursery.promote_word(capacity, 0, u64::from(self.old));
        let mut allocated = 0;
        for (index, slot) in self.slots.iter().enumerate() {
            if slot.occupied {
                free_bits.as_mut_slice(capacity)[0] &= !(1 << index);
                allocated += 1;
            }
        }
        let heap = RecordHeap {
            identity: self.identity,
            slots: std::mem::take(&mut self.slots),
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
        (heap, roots, self.committed, self.empty_list)
    }
}
