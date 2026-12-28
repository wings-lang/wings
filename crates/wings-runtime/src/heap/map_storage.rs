use super::map::{HamtNodeRef, MapEntry, RemoveOutcome, insert_into_node, remove_from_node};
use super::map_node::InplaceReplace;
use super::storage::{SlotExtraHandle, try_box};
use super::{HeapRef, MAP_LAYOUT, RecordHeap, Slot, WORK_CHUNK, map::MAX_MAP_ENTRIES};
use crate::{Reservation, ResourceAccount};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InplaceOutcome {
    FullSuccess,
    PartialSuccess {
        reused_ancestors: u32,
        copied_nodes: u32,
    },
    PartialFallback {
        shared_depth: u32,
    },
    SlotShared,
    Unsupported,
    MissingKey,
    RootShared,
}

impl InplaceOutcome {
    #[inline]
    pub(crate) fn is_success(self) -> bool {
        matches!(self, Self::FullSuccess | Self::PartialSuccess { .. })
    }
}

pub(crate) struct StoredMap {
    pub(super) root: Option<HamtNodeRef>,
    pub(crate) flags: u8,
    pub(crate) len: u16,
}

impl StoredMap {
    #[inline]
    pub(crate) fn empty(flags: u8) -> Self {
        Self {
            root: None,
            flags,
            len: 0,
        }
    }

    #[inline]
    pub(crate) fn key_is_str(&self) -> bool {
        (self.flags & super::map::MAP_FLAG_KEY_STR) != 0
    }

    #[inline]
    pub(crate) fn val_is_ref(&self) -> bool {
        (self.flags & super::map::MAP_FLAG_VAL_REF) != 0
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        usize::from(self.len)
    }

    #[inline]
    pub(crate) fn snapshot(&self) -> Self {
        Self {
            root: self.root.clone(),
            flags: self.flags,
            len: self.len,
        }
    }

    pub(crate) fn lookup(
        &self,
        hash: u64,
        key: u64,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Option<u64>, u32> {
        match &self.root {
            Some(root) => root.lookup(hash, key, 0, eq),
            None => Ok(None),
        }
    }

    pub(crate) fn entry_at(&self, index: usize) -> Option<MapEntry> {
        self.root.as_ref()?.entry_at(index)
    }

    pub(crate) fn read_window(&self, index: usize, output: &mut [(u64, u64)]) -> usize {
        let mut count = 0;
        if let Some(root) = &self.root {
            root.visit_window(index, output.len(), &mut |entry| {
                output[count] = (entry.key, entry.value);
                count += 1;
            });
        }
        count
    }
}

pub(crate) struct PreparedMap {
    pub(super) map: StoredMap,
    pub(super) charge: Option<Reservation>,
}

impl PreparedMap {
    pub(crate) fn empty(flags: u8) -> Self {
        Self {
            map: StoredMap::empty(flags),
            charge: None,
        }
    }

    pub(crate) fn from_insert(
        base: &StoredMap,
        entry: MapEntry,
        account: &ResourceAccount,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Self, u32> {
        let mut charge = None;
        match &base.root {
            None => {
                let root = HamtNodeRef::new_singleton(entry, account, &mut charge)?;
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(root.charged_bytes());
                Ok(Self {
                    map: StoredMap {
                        root: Some(root),
                        flags: base.flags,
                        len: 1,
                    },
                    charge,
                })
            }
            Some(root) => {
                let (new_root, added) = insert_into_node(root, entry, 0, account, &mut charge, eq)?;
                let new_len = usize::from(base.len) + usize::from(added);
                if new_len > MAX_MAP_ENTRIES {
                    return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
                }
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(new_root.charged_bytes());
                Ok(Self {
                    map: StoredMap {
                        root: Some(new_root),
                        flags: base.flags,
                        len: new_len as u16,
                    },
                    charge,
                })
            }
        }
    }

    pub(crate) fn from_remove(
        base: &StoredMap,
        hash: u64,
        key: u64,
        account: &ResourceAccount,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Self, u32> {
        let Some(root) = &base.root else {
            return Ok(Self {
                map: StoredMap::empty(base.flags),
                charge: None,
            });
        };
        let mut charge = None;
        match remove_from_node(root, hash, key, 0, account, &mut charge, eq)? {
            RemoveOutcome::Unchanged => Ok(Self {
                map: StoredMap {
                    root: Some(root.clone()),
                    flags: base.flags,
                    len: base.len,
                },
                charge: None,
            }),
            RemoveOutcome::RemovedEmpty => Ok(Self {
                map: StoredMap::empty(base.flags),
                charge: None,
            }),
            RemoveOutcome::SingleEntry(sole) => {
                let new_root = HamtNodeRef::new_singleton(sole, account, &mut charge)?;
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(new_root.charged_bytes());
                Ok(Self {
                    map: StoredMap {
                        root: Some(new_root),
                        flags: base.flags,
                        len: 1,
                    },
                    charge,
                })
            }
            RemoveOutcome::Updated(new_root) => {
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(new_root.charged_bytes());
                Ok(Self {
                    map: StoredMap {
                        root: Some(new_root),
                        flags: base.flags,
                        len: base.len - 1,
                    },
                    charge,
                })
            }
        }
    }
}

pub(super) enum MapStorage {
    Empty,
    One(StoredMap),
    Pool(Box<MapPool>),
}

impl MapStorage {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(_) => false,
            Self::Pool(pool) => pool.live == 0,
        }
    }

    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        match self {
            Self::Empty | Self::One(_) => false,
            Self::Pool(pool) => {
                pool.entries.capacity() > 4
                    && (pool.live == 0 || pool.entries.capacity() > pool.live * 2)
            }
        }
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> Option<&StoredMap> {
        match self {
            Self::Empty => None,
            Self::One(map) => (index == 0).then_some(map),
            Self::Pool(pool) => pool.entries.get(index as usize).and_then(Option::as_ref),
        }
    }

    pub(super) fn insert(&mut self, map: StoredMap) -> Result<u32, String> {
        match self {
            Self::Empty => {
                *self = Self::One(map);
                Ok(0)
            }
            Self::One(_) => {
                let mut pool = try_box(MapPool {
                    entries: Vec::new(),
                    free: Vec::new(),
                    live: 0,
                })?;
                pool.entries
                    .try_reserve(2)
                    .map_err(|error| error.to_string())?;
                pool.free
                    .try_reserve(2)
                    .map_err(|error| error.to_string())?;
                let Self::One(first) = std::mem::replace(self, Self::Empty) else {
                    unreachable!()
                };
                pool.entries.push(Some(first));
                pool.entries.push(Some(map));
                pool.live = 2;
                *self = Self::Pool(pool);
                Ok(1)
            }
            Self::Pool(pool) => pool.insert(map),
        }
    }

    #[inline]
    pub(super) fn remove(&mut self, index: u32) -> Option<StoredMap> {
        match self {
            Self::Empty => None,
            Self::One(_) if index == 0 => {
                let Self::One(map) = std::mem::replace(self, Self::Empty) else {
                    unreachable!()
                };
                Some(map)
            }
            Self::One(_) => None,
            Self::Pool(pool) => pool.remove(index),
        }
    }

    pub(super) fn compact(&mut self, slots: &mut [Slot], force_demote: bool) -> bool {
        let Self::Pool(pool) = self else {
            return false;
        };
        let live = pool.live;
        if live == 0 {
            if force_demote || pool.entries.capacity() > 4 {
                *self = Self::Empty;
                return true;
            }
            return false;
        }
        if live == 1 && (force_demote || pool.entries.capacity() > 4) {
            for slot in slots.iter_mut() {
                if slot.occupied
                    && let Some(old_idx) = slot.extra.map_index()
                    && let Some(map) = pool.entries[old_idx as usize].take()
                {
                    slot.extra = SlotExtraHandle::map(0);
                    *self = Self::One(map);
                    return true;
                }
            }
            *self = Self::Empty;
            return true;
        }
        if pool.entries.capacity() <= live.max(if force_demote { live } else { 4 }) {
            return false;
        }
        let mut new_entries = Vec::new();
        let mut new_free = Vec::new();
        if new_entries.try_reserve_exact(live).is_err() || new_free.try_reserve_exact(live).is_err()
        {
            return false;
        }
        for slot in slots.iter_mut() {
            if slot.occupied
                && let Some(old_idx) = slot.extra.map_index()
                && let Some(map) = pool.entries[old_idx as usize].take()
            {
                let next_idx = new_entries.len() as u32;
                new_entries.push(Some(map));
                slot.extra = SlotExtraHandle::map(next_idx);
            }
        }
        pool.entries = new_entries;
        pool.free = new_free;
        true
    }
}

pub(super) struct MapPool {
    entries: Vec<Option<StoredMap>>,
    free: Vec<u32>,
    live: usize,
}

impl MapPool {
    fn insert(&mut self, map: StoredMap) -> Result<u32, String> {
        if let Some(index) = self.free.pop() {
            self.entries[index as usize] = Some(map);
            self.live += 1;
            return Ok(index);
        }
        let index = u32::try_from(self.entries.len())
            .map_err(|_| "map table index exhausted".to_string())?;
        self.entries
            .try_reserve(1)
            .map_err(|error| error.to_string())?;
        self.free
            .try_reserve(self.entries.len() + 1 - self.free.len())
            .map_err(|error| error.to_string())?;
        self.entries.push(Some(map));
        self.live += 1;
        Ok(index)
    }

    fn remove(&mut self, index: u32) -> Option<StoredMap> {
        let removed = self.entries.get_mut(index as usize)?.take()?;
        self.live -= 1;
        debug_assert!(self.free.len() < self.free.capacity());
        self.free.push(index);
        Some(removed)
    }
}

impl RecordHeap {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn trace_map_window(
        &mut self,
        map_index: u32,
        start: usize,
        limit: usize,
        young_only: bool,
        marks: &mut [u64; super::MARK_BITMAP_WORDS],
        pending: &mut usize,
        worklist: *mut u16,
    ) -> (usize, bool) {
        let Some(stored) = self.maps.get(map_index) else {
            return (0, false);
        };
        let Some(root) = &stored.root else {
            return (0, false);
        };
        if !stored.key_is_str() && !stored.val_is_ref() {
            return (0, false);
        }
        let remaining = stored.len().saturating_sub(start);
        let count = limit.min(WORK_CHUNK).min(remaining);
        let mut targets = [0u16; WORK_CHUNK * 2];
        let mut used = 0;
        root.visit_window(start, count, &mut |entry| {
            if stored.key_is_str() {
                targets[used] = self.decode_reference(entry.key).slot as u16;
                used += 1;
            }
            if stored.val_is_ref() {
                targets[used] = self.decode_reference(entry.value).slot as u16;
                used += 1;
            }
        });
        let cap = self.slots.len();
        for &target in &targets[..used] {
            let index = usize::from(target);
            if !young_only || !self.nursery.is_old(cap, index) {
                self.mark(index, marks, pending, worklist);
            }
        }
        (count, count < remaining)
    }

    #[inline]
    pub(crate) fn is_map(&self, reference: HeapRef) -> bool {
        self.validate(reference)
            .is_ok_and(|slot| slot.layout == MAP_LAYOUT && slot.extra.map_index().is_some())
    }

    pub(crate) fn map(&self, reference: HeapRef) -> Result<&StoredMap, String> {
        let slot = self.validate(reference)?;
        if slot.layout != MAP_LAYOUT {
            return Err("expected a map".into());
        }
        let map_idx = slot
            .extra
            .map_index()
            .ok_or_else(|| "missing occupied map".to_string())?;
        self.maps
            .get(map_idx)
            .ok_or_else(|| "missing occupied map".to_string())
    }

    pub(crate) fn replace_unique_outcome(
        &mut self,
        reference: HeapRef,
        entry: MapEntry,
    ) -> InplaceOutcome {
        let cap = self.slots.len();
        let slot_idx = reference.slot as usize;
        let (index, slot_unique) = {
            let Ok(slot) = self.validate(reference) else {
                return InplaceOutcome::Unsupported;
            };
            if slot.layout != MAP_LAYOUT {
                return InplaceOutcome::Unsupported;
            }
            let Some(index) = slot.extra.map_index() else {
                return InplaceOutcome::Unsupported;
            };
            (index, slot.unique != 0)
        };
        let is_old = self.nursery.is_old(cap, slot_idx);
        let account = &self.account;
        let slots = &self.slots;
        let buffers = &self.buffers;
        let mut charge: Option<Reservation> = None;
        let (outcome, charged) = {
            let map = match &mut self.maps {
                MapStorage::One(map) if index == 0 => Some(map),
                MapStorage::Pool(pool) => pool
                    .entries
                    .get_mut(index as usize)
                    .and_then(Option::as_mut),
                _ => None,
            };
            let Some(map) = map else {
                return InplaceOutcome::Unsupported;
            };
            if !slot_unique {
                return InplaceOutcome::SlotShared;
            }
            // Preserve barrier-free generational minor GC: an old-generation map
            // with reference keys/values must never acquire a young-generation
            // child in place.
            if map.flags != 0 && is_old {
                return InplaceOutcome::SlotShared;
            }
            let key_is_str = map.key_is_str();
            let Some(root) = map.root.as_mut() else {
                return InplaceOutcome::MissingKey;
            };
            let replace_result = if key_is_str {
                let mut eq = |left: u64, right: u64| {
                    left == right
                        || matches!(
                            (
                                RecordHeap::string_bytes_parts(slots, buffers, left),
                                RecordHeap::string_bytes_parts(slots, buffers, right),
                            ),
                            (Some(a), Some(b)) if a == b
                        )
                };
                root.replace_unique_outcome(entry, 0, account, &mut charge, &mut eq)
            } else {
                let mut eq = |left: u64, right: u64| left == right;
                root.replace_unique_outcome(entry, 0, account, &mut charge, &mut eq)
            };
            let outcome = match replace_result {
                InplaceReplace::Full => InplaceOutcome::FullSuccess,
                InplaceReplace::Partial {
                    reused_ancestors,
                    copied_nodes,
                } => InplaceOutcome::PartialSuccess {
                    reused_ancestors,
                    copied_nodes,
                },
                InplaceReplace::PartialFallback { shared_depth } => {
                    InplaceOutcome::PartialFallback { shared_depth }
                }
                InplaceReplace::MissingKey => InplaceOutcome::MissingKey,
                InplaceReplace::Shared(0) => InplaceOutcome::RootShared,
                InplaceReplace::Shared(depth) => InplaceOutcome::PartialFallback {
                    shared_depth: depth,
                },
            };
            let charged = if outcome.is_success() {
                charge.take().map_or(0, Reservation::into_raw_bytes)
            } else {
                0
            };
            (outcome, charged)
        };
        if charged != 0 {
            self.map_bytes += charged as u32;
        }
        outcome
    }

    #[cfg(test)]
    pub(crate) fn replace_unique_scalar_outcome(
        &mut self,
        reference: HeapRef,
        entry: MapEntry,
    ) -> InplaceOutcome {
        self.replace_unique_outcome(reference, entry)
    }

    pub(crate) fn allocate_map_chunk(
        &mut self,
        prepared: &mut Option<PreparedMap>,
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        if prepared.is_none() {
            return Err("missing prepared map".into());
        }
        let end = (*cursor + WORK_CHUNK).min(self.slots.len());
        let index = match self.find_free_slot(*cursor, end) {
            Some(index) => index,
            None => {
                *cursor = end;
                if end == self.slots.len() {
                    if self.slots.len() < usize::from(self.max_capacity) {
                        self.grow()?;
                        self.find_free_slot(0, self.slots.len())
                            .ok_or(crate::RuntimeError::HeapCapacityExhausted)?
                    } else {
                        return Err(crate::RuntimeError::HeapCapacityExhausted.into());
                    }
                } else {
                    return Ok(None);
                }
            }
        };
        let mut item = prepared.take().ok_or("missing prepared map")?;
        let map_len = item.map.len() as u64;
        let map_flags = u64::from(item.map.flags);
        let map_index = match self.maps.insert(item.map) {
            Ok(idx) => idx,
            Err(err) => {
                // `item.charge` drops here and refunds atomically.
                return Err(err);
            }
        };
        let charged = item.charge.take().map_or(0, Reservation::into_raw_bytes);
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields = [map_len, map_flags];
            slot.extra = SlotExtraHandle::map(map_index);
            slot.layout = MAP_LAYOUT;
            slot.occupied = true;
            slot.unique = 1;
            slot.generation
        };
        self.mark_slot_occupied(index);
        self.map_bytes += charged as u32;
        self.allocated += 1;
        #[cfg(feature = "transfer-probe")]
        super::slot_probe::record_slow_new_slot(MAP_LAYOUT);
        self.free_hint = (index + 1) as u16;
        Ok(Some(HeapRef {
            heap: self.identity,
            slot: index as u32,
            generation,
        }))
    }
}
