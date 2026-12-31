use super::map::{
    HamtNodeRef, MAP_FLAG_ALL_BOOL_VALUES, MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry,
    drain_map_nodes_chunk, release_map_nodes_chunk,
};
use super::map_traverse::InplaceReplace;
use super::storage::{SlotExtraHandle, try_box};
use super::{HeapRef, MAP_LAYOUT, RecordHeap, Slot, WORK_CHUNK};
use crate::ResourceAccount;

mod stored;
pub(crate) use stored::{InplaceOutcome, PreparedMap, StoredMap};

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
            Self::Pool(pool) => pool.live == 0 && pool.deferred.is_empty(),
        }
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Pool(pool) => pool.live,
        }
    }

    #[inline]
    pub(super) fn has_deferred(&self) -> bool {
        matches!(self, Self::Pool(pool) if !pool.deferred.is_empty())
    }

    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        match self {
            Self::Empty | Self::One(_) => false,
            Self::Pool(pool) => {
                !pool.deferred.is_empty()
                    || (pool.entries.capacity() > 4
                        && (pool.live == 0 || pool.entries.capacity() > pool.live * 2))
            }
        }
    }

    pub(super) fn release_root_chunked(
        &mut self,
        root: Option<HamtNodeRef>,
        limit: usize,
        local_account: &ResourceAccount,
    ) -> u64 {
        let Some(root) = root else {
            return 0;
        };
        if let Self::Pool(pool) = self {
            let eff_limit = if pool.deferred.is_empty() { limit } else { 0 };
            return release_map_nodes_chunk(
                Some(root),
                eff_limit,
                Some(local_account),
                &mut pool.deferred,
            );
        }
        let mut overflow = Vec::new();
        let refunded =
            release_map_nodes_chunk(Some(root), limit, Some(local_account), &mut overflow);
        if overflow.is_empty() {
            return refunded;
        }
        match self {
            Self::Empty => {
                if let Ok(mut pool) = try_box(MapPool {
                    entries: Vec::new(),
                    free: Vec::new(),
                    live: 0,
                    deferred: Vec::new(),
                }) {
                    pool.deferred = overflow;
                    *self = Self::Pool(pool);
                    refunded
                } else {
                    refunded
                        + overflow
                            .into_iter()
                            .map(|node| {
                                super::map_remove::release_map_nodes(
                                    Some(node),
                                    Some(local_account),
                                )
                            })
                            .sum::<u64>()
                }
            }
            Self::One(_) => {
                let Ok(mut pool) = try_box(MapPool {
                    entries: Vec::new(),
                    free: Vec::new(),
                    live: 0,
                    deferred: Vec::new(),
                }) else {
                    return refunded
                        + overflow
                            .into_iter()
                            .map(|node| {
                                super::map_remove::release_map_nodes(
                                    Some(node),
                                    Some(local_account),
                                )
                            })
                            .sum::<u64>();
                };
                if pool.entries.try_reserve(1).is_err() || pool.free.try_reserve(1).is_err() {
                    return refunded
                        + overflow
                            .into_iter()
                            .map(|node| {
                                super::map_remove::release_map_nodes(
                                    Some(node),
                                    Some(local_account),
                                )
                            })
                            .sum::<u64>();
                }
                let Self::One(first) = std::mem::replace(self, Self::Empty) else {
                    unreachable!()
                };
                pool.entries.push(Some(first));
                pool.live = 1;
                pool.deferred = overflow;
                *self = Self::Pool(pool);
                refunded
            }
            Self::Pool(_) => unreachable!(),
        }
    }

    pub(super) fn drain_deferred(&mut self, limit: usize, local_account: &ResourceAccount) -> u64 {
        let Self::Pool(pool) = self else {
            return 0;
        };
        if pool.deferred.is_empty() {
            return 0;
        }
        let refunded = drain_map_nodes_chunk(&mut pool.deferred, limit, Some(local_account));
        if pool.deferred.is_empty() {
            pool.deferred.shrink_to_fit();
        }
        refunded
    }

    /// Extracts every live map root and deferred frontier node so
    /// `RecordHeap::drop` can release at most one chunk inline and offload the
    /// remainder to the bounded `HamtReaper`.
    pub(super) fn take_all_roots_for_drop(&mut self) -> Vec<HamtNodeRef> {
        let owned = std::mem::replace(self, Self::Empty);
        match owned {
            Self::Empty => Vec::new(),
            Self::One(mut map) => map.root.take().into_iter().collect(),
            Self::Pool(mut pool) => {
                let mut roots = std::mem::take(&mut pool.deferred);
                for entry in &mut pool.entries {
                    if let Some(mut map) = entry.take()
                        && let Some(root) = map.root.take()
                    {
                        roots.push(root);
                    }
                }
                roots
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
                    deferred: Vec::new(),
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
        if !pool.deferred.is_empty() {
            return false;
        }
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
    deferred: Vec<HamtNodeRef>,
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
    pub(super) fn trace_map_window(
        &mut self,
        window: super::map::MapTraceWindow,
        state: &mut super::map::MarkState<'_>,
    ) -> (usize, bool) {
        let Some(stored) = self.maps.get(window.map_index) else {
            return (0, false);
        };
        let Some(root) = &stored.root else {
            return (0, false);
        };
        if !stored.key_is_str() && !stored.val_is_ref() {
            return (0, false);
        }
        let remaining = stored.len().saturating_sub(window.start);
        let count = window.limit.min(WORK_CHUNK).min(remaining);
        let mut targets = [0u32; WORK_CHUNK * 2];
        let mut used = 0;
        root.visit_window(window.start, count, &mut |entry| {
            if stored.key_is_str() {
                targets[used] = self.decode_reference(entry.key).slot;
                used += 1;
            }
            if stored.val_is_ref() {
                targets[used] = self.decode_reference(entry.value).slot;
                used += 1;
            }
        });
        let cap = self.slots.len();
        for &target in &targets[..used] {
            let index = target as usize;
            if !window.young_only || !self.nursery.is_old(cap, index) {
                self.mark(index, state);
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
        let mut new_bytes = 0u64;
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
            if map.ref_flags() != 0 && is_old {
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
                root.replace_unique_outcome(entry, 0, account, &mut new_bytes, &mut eq)
            } else {
                let mut eq = |left: u64, right: u64| left == right;
                root.replace_unique_outcome(entry, 0, account, &mut new_bytes, &mut eq)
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
            if outcome.is_success() && entry.value > 1 {
                map.flags &= !MAP_FLAG_ALL_BOOL_VALUES;
            }
            let charged = if outcome.is_success() { new_bytes } else { 0 };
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
                    if self.slots.len() < self.max_capacity() {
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
        let item = prepared.take().ok_or("missing prepared map")?;
        let map_len = item.map.len() as u64;
        let map_flags = u64::from(item.map.ref_flags());
        let is_shared_import = item.new_node_bytes == 0 && item.map.root.is_some();
        let map_index = match self.maps.insert(item.map) {
            Ok(idx) => idx,
            Err(err) => {
                // Uninstalled map nodes drop and refund their own physical owners.
                return Err(err);
            }
        };
        let charged = item.new_node_bytes;
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields = [map_len, map_flags];
            slot.extra = SlotExtraHandle::map(map_index);
            slot.layout = MAP_LAYOUT;
            slot.occupied = true;
            slot.unique = u8::from(!is_shared_import);
            slot.generation
        };
        self.mark_slot_occupied(index);
        self.map_bytes += charged as u32;
        self.allocated += 1;
        #[cfg(feature = "transfer-probe")]
        super::slot_probe::record_slow_new_slot(MAP_LAYOUT);
        self.free_hint = (index + 1) as u32;
        Ok(Some(HeapRef {
            heap: self.identity,
            slot: index as u32,
            generation,
        }))
    }
}
