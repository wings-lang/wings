use super::storage::try_box;
use super::*;

pub(super) enum BufferStorage {
    Empty,
    /// Inline single-buffer fast path (index 0): avoids both `Box<BufferPool>`
    /// and its `Vec` backing allocation for single-buffer actors.
    One(StoredBuffer),
    Pool(Box<BufferPool>),
}

impl BufferStorage {
    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::One(_) => false,
            Self::Pool(pool) => pool.is_empty(),
        }
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(_) => 1,
            Self::Pool(pool) => pool.live_count(),
        }
    }

    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        match self {
            Self::Empty | Self::One(_) => false,
            Self::Pool(pool) => pool.has_spare(),
        }
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> Option<&StoredBuffer> {
        match self {
            Self::Empty => None,
            Self::One(buf) => (index == 0).then_some(buf),
            Self::Pool(pool) => pool.get(index),
        }
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> Option<&mut StoredBuffer> {
        match self {
            Self::Empty => None,
            Self::One(buf) => (index == 0).then_some(buf),
            Self::Pool(pool) => pool.get_mut(index),
        }
    }

    /// Inserts a byte buffer, returning its slot index and charged bytes.
    ///
    /// The owning `ByteBuffer` (with its live `Reservation`) is only detached
    /// after every allocation the insertion needs has succeeded: converting
    /// up-front would strand the charge whenever `try_reserve` or the pool
    /// allocation fails, permanently leaking the reserved quota because
    /// `StoredBuffer` has no `Drop` refund.
    pub(super) fn insert(&mut self, buffer: ByteBuffer) -> Result<(u32, u64), String> {
        match self {
            Self::Empty => {
                let charged = buffer.charged_bytes();
                *self = Self::One(buffer.into_stored());
                Ok((0, charged))
            }
            Self::One(_) => {
                let mut pool = BufferPool::new()?;
                pool.entries
                    .try_reserve(2)
                    .map_err(|error| error.to_string())?;
                pool.free
                    .try_reserve(2)
                    .map_err(|error| error.to_string())?;
                let Self::One(first) = std::mem::replace(self, Self::Empty) else {
                    unreachable!()
                };
                let charged = buffer.charged_bytes();
                pool.entries.push(Some(first));
                pool.entries.push(Some(buffer.into_stored()));
                pool.live = 2;
                *self = Self::Pool(pool);
                Ok((1, charged))
            }
            Self::Pool(pool) => pool.insert(buffer),
        }
    }

    #[inline]
    pub(super) fn remove(&mut self, index: u32) -> Option<StoredBuffer> {
        match self {
            Self::Empty => None,
            Self::One(_) if index == 0 => {
                let Self::One(buf) = std::mem::replace(self, Self::Empty) else {
                    unreachable!()
                };
                Some(buf)
            }
            Self::One(_) => None,
            Self::Pool(pool) => pool.remove(index),
        }
    }

    pub(super) fn compact(&mut self, slots: &mut [Slot], force_demote: bool) -> bool {
        let Self::Pool(pool) = self else {
            return false;
        };
        let live = pool.live_count();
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
                    && let Some(old_idx) = slot.extra.buffer_index()
                    && let Some(buf) = pool.entries[old_idx as usize].take()
                {
                    slot.extra = SlotExtraHandle::buffer(0);
                    *self = Self::One(buf);
                    return true;
                }
            }
            *self = Self::Empty;
            return true;
        }
        let had_spare = pool.has_spare();
        if pool.compact(slots) {
            *self = Self::Empty;
            return true;
        }
        had_spare
    }
}

pub(super) struct BufferPool {
    entries: Vec<Option<StoredBuffer>>,
    free: Vec<u32>,
    live: usize,
}

impl BufferPool {
    pub(super) fn new() -> Result<Box<Self>, &'static str> {
        try_box(Self {
            entries: Vec::new(),
            free: Vec::new(),
            live: 0,
        })
    }

    #[inline]
    pub(super) fn live_count(&self) -> usize {
        self.live
    }

    #[inline]
    pub(super) fn is_empty(&self) -> bool {
        self.live == 0
    }

    /// Free-list capacity is a required reserve (it must cover every entry so
    /// `remove` never allocates), so only surplus entry capacity counts.
    /// Keep up to 2 spare entries (min capacity 4) so active actors alternating
    /// between 1 and 2 buffers across idle boundaries do not thrash
    /// `BufferPool` allocation and compaction on every message hop.
    #[inline]
    pub(super) fn has_spare(&self) -> bool {
        self.entries.capacity() > 4 && (self.live == 0 || self.entries.capacity() > self.live * 2)
    }

    /// Compacts live buffer entries down to exact capacity `live`, remapping
    /// `SlotExtraHandle::buffer` indices. Returns `true` when empty so the
    /// caller can drop the pool entirely.
    pub(super) fn compact(&mut self, slots: &mut [Slot]) -> bool {
        let live = self.live;
        if live == 0 {
            return true;
        }
        if !self.has_spare() {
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
                && let Some(old_idx) = slot.extra.buffer_index()
                && let Some(buffer) = self.entries[old_idx as usize].take()
            {
                let next_idx = new_entries.len() as u32;
                new_entries.push(Some(buffer));
                slot.extra = SlotExtraHandle::buffer(next_idx);
            }
        }
        self.entries = new_entries;
        self.free = new_free;
        false
    }

    #[inline]
    pub(super) fn get(&self, index: u32) -> Option<&StoredBuffer> {
        self.entries.get(index as usize).and_then(Option::as_ref)
    }

    #[inline]
    pub(super) fn get_mut(&mut self, index: u32) -> Option<&mut StoredBuffer> {
        self.entries
            .get_mut(index as usize)
            .and_then(Option::as_mut)
    }

    pub(super) fn insert(&mut self, buffer: ByteBuffer) -> Result<(u32, u64), String> {
        let charged = buffer.charged_bytes();
        if let Some(index) = self.free.pop() {
            self.entries[index as usize] = Some(buffer.into_stored());
            self.live += 1;
            return Ok((index, charged));
        }
        let index = u32::try_from(self.entries.len())
            .map_err(|_| "byte buffer table index exhausted".to_string())?;
        self.entries
            .try_reserve(1)
            .map_err(|error| error.to_string())?;
        // Keep free-list capacity >= entry count so `remove` never allocates
        // and a vacated slot can always be recycled.
        self.free
            .try_reserve(self.entries.len() + 1 - self.free.len())
            .map_err(|error| error.to_string())?;
        self.entries.push(Some(buffer.into_stored()));
        self.live += 1;
        Ok((index, charged))
    }

    #[inline]
    pub(super) fn remove(&mut self, index: u32) -> Option<StoredBuffer> {
        let removed = self.entries.get_mut(index as usize)?.take()?;
        self.live -= 1;
        debug_assert!(self.free.len() < self.free.capacity());
        self.free.push(index);
        Some(removed)
    }
}

impl RecordHeap {
    #[inline]
    pub(crate) fn has_spare_buffers(&self) -> bool {
        self.spare_buffers.as_deref().is_some_and(|v| !v.is_empty())
            || self.buffers.has_spare()
            || self.maps.has_spare()
    }

    pub(crate) fn drop_spare_buffer(&mut self) {
        let _ = self.drop_spare_buffer_inner(false);
    }

    pub(crate) fn drop_spare_buffer_full(&mut self) -> bool {
        self.drop_spare_buffer_inner(true)
    }

    #[inline]
    pub(crate) fn has_deferred_maps(&self) -> bool {
        self.maps.has_deferred()
    }

    /// Drains at most `limit` deferred HAMT nodes, refunding each physically
    /// freed node's owner strictly after deallocation. Returns `true` if any
    /// deferred nodes remain.
    pub(crate) fn drain_deferred_maps_chunk(&mut self, limit: usize) -> bool {
        if !self.maps.has_deferred() {
            return false;
        }
        let local_freed = self.maps.drain_deferred(limit, &self.account);
        self.map_bytes = self.map_bytes.saturating_sub(local_freed as u32);
        self.maps.has_deferred()
    }

    fn drop_spare_buffer_inner(&mut self, force_demote: bool) -> bool {
        let mut reclaimed = false;
        if let Some(spares) = self.spare_buffers.take() {
            let mut spare_bytes = 0u64;
            for spare in *spares {
                #[cfg(feature = "transfer-probe")]
                super::spare_probe::record_drain(spare.charged_bytes as usize);
                spare_bytes += u64::from(spare.charged_bytes);
            }
            self.account.refund_bytes(spare_bytes);
            reclaimed = true;
        }
        if self.maps.has_deferred() {
            let local_freed = self
                .maps
                .drain_deferred(super::map::MAP_RELEASE_CHUNK, &self.account);
            self.map_bytes = self.map_bytes.saturating_sub(local_freed as u32);
            reclaimed = true;
        }
        let had_ov = self.overflow.has_spare();
        self.overflow
            .compact(&self.account, &mut self.slots, self.schemas.as_slice(), 0);
        if had_ov {
            reclaimed = true;
        }
        if self.buffers.compact(&mut self.slots, force_demote) {
            reclaimed = true;
        }
        if self.maps.compact(&mut self.slots, force_demote) {
            reclaimed = true;
        }
        reclaimed
    }

    pub(super) fn push_spare_buffer(&mut self, mut buffer: StoredBuffer) {
        if buffer.charged_bytes == 0 || !buffer.clear_if_owned() {
            self.account.refund_bytes(u64::from(buffer.charged_bytes));
            return;
        }
        let spares = self
            .spare_buffers
            .get_or_insert_with(|| Box::new(Vec::new()));
        if spares.len() == SPARE_BUFFER_SLOTS {
            // Pool is full: evict oldest slot (FIFO) and append the newly recycled buffer.
            let evicted = spares.remove(0);
            #[cfg(feature = "transfer-probe")]
            super::spare_probe::record_evict(evicted.charged_bytes as usize);
            self.account.refund_bytes(u64::from(evicted.charged_bytes));
        }
        #[cfg(feature = "transfer-probe")]
        super::spare_probe::record_push(buffer.charged_bytes as usize);
        spares.push(buffer);
    }

    pub(super) const FLAG_SHRINK_PENDING_GROW: u8 = 1 << 0;
    pub(super) const FLAG_SHRINK_PRESSURE: u8 = 1 << 1;
    pub(super) const FLAG_HIBERNATE_NEEDED: u8 = 1 << 2;
    pub(super) const FLAG_WRAP_GENERATIONS: u8 = 1 << 3;

    #[inline]
    pub(super) fn min_capacity(&self) -> usize {
        usize::from(self.min_capacity_m1) + 1
    }

    #[inline]
    pub(crate) fn max_capacity(&self) -> usize {
        usize::from(self.max_capacity_m1) + 1
    }

    #[inline]
    pub(super) fn hibernate_needed(&self) -> bool {
        (self.flags & Self::FLAG_HIBERNATE_NEEDED) != 0
    }

    #[inline]
    pub(super) fn set_hibernate_needed(&mut self, value: bool) {
        if value {
            self.flags |= Self::FLAG_HIBERNATE_NEEDED;
        } else {
            self.flags &= !Self::FLAG_HIBERNATE_NEEDED;
        }
    }

    #[inline]
    pub(super) fn wrap_generations(&self) -> bool {
        (self.flags & Self::FLAG_WRAP_GENERATIONS) != 0
    }

    pub(super) fn layout_is_leaf(&self, layout: u16) -> bool {
        if matches!(layout, BYTES_LAYOUT | STRING_LAYOUT) {
            return true;
        }
        let index = usize::from(layout);
        index < usize::from(self.layout_count)
            && !self.schemas[index].fields[..self.schemas[index].count].contains(&FieldType::Ref)
    }

    /// Sweeps every occupied slot other than `keep` when `keep` is the sole
    /// live leaf root (no outgoing `Ref` fields), reclaiming dead temporaries
    /// in O(slots.len()) without a full GC cycle.
    pub(crate) fn sweep_except_sole_leaf(&mut self, keep: HeapRef) {
        if self.allocated <= 1 {
            return;
        }
        let keep_idx = keep.slot as usize;
        let is_leaf = self
            .slots
            .get(keep_idx)
            .filter(|s| s.occupied && s.generation == keep.generation)
            .is_some_and(|s| self.layout_is_leaf(s.layout));
        if !is_leaf {
            return;
        }
        let total_slots = self.slots.len();
        let total_words = FreeBits::len(total_slots);
        for word_index in 0..total_words {
            let base = word_index * 64;
            let count = total_slots.saturating_sub(base).min(64);
            let valid_mask = if count == 64 {
                u64::MAX
            } else {
                (1u64 << count) - 1
            };
            let mut occupied = (!self.free_bits.as_slice(total_slots)[word_index]) & valid_mask;
            while occupied != 0 {
                let bit = occupied.trailing_zeros() as usize;
                occupied &= occupied - 1;
                let idx = base + bit;
                if idx != keep_idx && self.slots[idx].occupied {
                    self.reclaim_slot_to_spares(idx);
                    if self.allocated <= 1 {
                        return;
                    }
                }
            }
        }
    }

    pub(super) fn reclaim_slot_to_spares(&mut self, idx: usize) {
        let extra = std::mem::replace(&mut self.slots[idx].extra, SlotExtraHandle::NONE);
        if let Some(overflow_idx) = extra.overflow_index() {
            self.overflow.free_entry(&self.account, overflow_idx);
        } else if let Some(buf_idx) = extra.buffer_index() {
            if let Some(buffer) = self.buffers.remove(buf_idx) {
                self.buffer_bytes -= buffer.charged_bytes;
                self.push_spare_buffer(buffer);
            }
        } else if let Some(map_idx) = extra.map_index()
            && let Some(stored) = self.maps.remove(map_idx)
        {
            let local_freed = self.maps.release_root_chunked(
                stored.root,
                super::map::MAP_RELEASE_CHUNK,
                &self.account,
            );
            self.map_bytes = self.map_bytes.saturating_sub(local_freed as u32);
        }
        let cap = self.slots.len();
        self.nursery.clear_old(cap, idx >> 6, idx & 63);
        let wrap = self.wrap_generations();
        let retired = {
            let slot = &mut self.slots[idx];
            slot.occupied = false;
            slot.unique = 0;
            slot.poison_if_checked();
            slot.generation = advance_generation(slot.generation, wrap);
            slot.generation == 0
        };
        self.allocated -= 1;
        if retired {
            self.retired += 1;
        } else {
            self.mark_slot_free(idx);
            self.free_hint = self.free_hint.min(idx as u32);
        }
    }
}
