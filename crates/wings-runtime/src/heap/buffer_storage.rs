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
            let freed = self.maps.drain_deferred(usize::MAX);
            if freed > 0 {
                self.map_bytes -= freed as u32;
                self.account.refund_bytes(freed);
            }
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
}
