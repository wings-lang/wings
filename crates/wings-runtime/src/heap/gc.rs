use super::*;

impl RecordHeap {
    pub fn collect(&mut self, roots: &ShadowRoots) -> Result<CollectionStats, String> {
        let mut collection = self.begin_collection(roots)?;
        loop {
            if let Some(stats) = self.collect_chunk(roots, &mut collection) {
                return Ok(stats);
            }
        }
    }

    pub(crate) fn begin_collection(&self, roots: &ShadowRoots) -> Result<Collection, String> {
        if roots.heap != self.identity {
            return Err("shadow roots belong to a different heap".into());
        }
        self.begin_collection_slice(roots.active_slice(), false)
    }

    pub(crate) fn begin_minor_collection_slice(
        &self,
        active_roots: &[u64],
    ) -> Result<Collection, String> {
        self.begin_collection_slice(active_roots, true)
    }

    fn begin_collection_slice(
        &self,
        active_roots: &[u64],
        minor: bool,
    ) -> Result<Collection, String> {
        for &encoded in active_roots {
            if encoded != 0 {
                self.import_reference(encoded)?;
            }
        }
        Ok(Collection {
            minor,
            phase: CollectionPhase::Roots,
            cursor: 0,
            pending: 0,
            before: usize::from(self.allocated),
            retained: 0,
            reclaimed: 0,
            mark_bits: [0; MARK_BITMAP_WORDS],
            inline_worklist: [0; INLINE_WORKLIST_CAP],
            emergency_worklist: None,
            map_trace: None,
        })
    }

    pub(crate) fn collect_chunk(
        &mut self,
        roots: &ShadowRoots,
        collection: &mut Collection,
    ) -> Option<CollectionStats> {
        self.collect_chunk_recycling(roots, collection, 0, &mut None)
    }

    pub(crate) fn collect_chunk_recycling(
        &mut self,
        roots: &ShadowRoots,
        collection: &mut Collection,
        recycle_len: usize,
        recycled: &mut Option<ByteBuffer>,
    ) -> Option<CollectionStats> {
        self.collect_chunk_recycling_slice(roots.active_slice(), collection, recycle_len, recycled)
    }

    pub(crate) fn collect_chunk_recycling_slice(
        &mut self,
        active_roots: &[u64],
        collection: &mut Collection,
        recycle_len: usize,
        recycled: &mut Option<ByteBuffer>,
    ) -> Option<CollectionStats> {
        match collection.phase {
            CollectionPhase::Roots => {
                let root_count = active_roots.len();
                if collection.cursor == 0 {
                    if recycled.is_none()
                        && recycle_len != 0
                        && let Some(spares) = self.spare_buffers.as_deref_mut()
                        && let Some(pos) = spares.iter().position(|spare| {
                            spare.is_owned_with_capacity(recycle_len)
                                && u64::from(spare.charged_bytes) == recycle_len as u64
                        })
                    {
                        let mut spare = spares.swap_remove(pos);
                        spare.clear_if_owned();
                        *recycled = Some(spare.into_byte_buffer(self.identity, &self.account));
                    }
                    // Secure the worklist before draining spare buffers: the
                    // worklist is a native allocation unaffected by account
                    // refunds, so draining first cannot help it succeed, and
                    // an abort would otherwise throw away the recycled buffers
                    // for a collection that never ran.
                    if collection.minor && !self.has_young() {
                        self.minor_collections = self.minor_collections.saturating_add(1);
                        return Some(CollectionStats {
                            before: collection.before,
                            retained: collection.before,
                            reclaimed: 0,
                        });
                    }
                    let cap = self.slots.len();
                    if root_count > 0 && cap > INLINE_WORKLIST_CAP && self.worklist.is_none() {
                        match allocate_array(cap, 0u16) {
                            Ok(worklist) => {
                                let ptr = Box::into_raw(worklist) as *mut u16;
                                self.worklist = std::ptr::NonNull::new(ptr);
                            }
                            Err(_) => {
                                if let Some(guard) =
                                    oom_reserve::EmergencyWorklistGuard::try_acquire()
                                {
                                    collection.emergency_worklist = Some(guard);
                                } else {
                                    return Some(CollectionStats {
                                        before: collection.before,
                                        retained: collection.before,
                                        reclaimed: 0,
                                    });
                                }
                            }
                        }
                    }
                    if let Some(spares) = self.spare_buffers.as_deref_mut() {
                        let mut spare_bytes = 0u64;
                        for spare in spares.drain(..) {
                            #[cfg(feature = "transfer-probe")]
                            super::spare_probe::record_drain(spare.charged_bytes as usize);
                            spare_bytes += u64::from(spare.charged_bytes);
                        }
                        self.account.refund_bytes(spare_bytes);
                    }
                }
                let wl_ptr = if self.slots.len() <= INLINE_WORKLIST_CAP {
                    collection.inline_worklist.as_mut_ptr()
                } else if let Some(emergency) = collection.emergency_worklist.as_mut() {
                    emergency.as_mut_ptr()
                } else {
                    self.worklist
                        .map_or(std::ptr::null_mut(), std::ptr::NonNull::as_ptr)
                };
                let cap = self.slots.len();
                let end = (collection.cursor + WORK_CHUNK).min(root_count);
                for &encoded in &active_roots[collection.cursor..end] {
                    if encoded != 0 {
                        let index = encoded as u32 as usize;
                        if !collection.minor || !self.nursery.is_old(cap, index) {
                            self.mark(
                                index,
                                &mut collection.mark_bits,
                                &mut collection.pending,
                                wl_ptr,
                            );
                        }
                    }
                }
                collection.cursor = end;
                if end == root_count {
                    collection.phase = CollectionPhase::Trace;
                    collection.cursor = 0;
                }
            }
            CollectionPhase::Trace => {
                let wl_ptr = if self.slots.len() <= INLINE_WORKLIST_CAP {
                    collection.inline_worklist.as_mut_ptr()
                } else if let Some(emergency) = collection.emergency_worklist.as_mut() {
                    emergency.as_mut_ptr()
                } else {
                    self.worklist
                        .map_or(std::ptr::null_mut(), std::ptr::NonNull::as_ptr)
                };
                let cap = self.slots.len();
                let mut steps = 0usize;
                while steps < WORK_CHUNK {
                    if let Some((map_idx, entry_idx)) = collection.map_trace {
                        let (count, more) = self.trace_map_window(
                            super::map::MapTraceWindow {
                                map_index: map_idx,
                                start: entry_idx,
                                limit: WORK_CHUNK - steps,
                                young_only: collection.minor,
                            },
                            super::map::MarkState {
                                marks: &mut collection.mark_bits,
                                pending: &mut collection.pending,
                                worklist: wl_ptr,
                            },
                        );
                        collection.map_trace = more.then_some((map_idx, entry_idx + count));
                        steps += count;
                        continue;
                    }
                    if collection.pending == 0 {
                        break;
                    }
                    collection.pending -= 1;
                    steps += 1;
                    // SAFETY: `pending` was pushed by `mark` onto a non-null worklist of len `>= slots.len()`.
                    let slot_index = usize::from(unsafe { *wl_ptr.add(collection.pending) });
                    let slot = &self.slots[slot_index];
                    if matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT) {
                        continue;
                    }
                    if slot.layout == INT_SLICE_LAYOUT {
                        if slot.extra.is_none() {
                            let target = self.decode_reference(slot.inline_fields[0]).slot as usize;
                            if !collection.minor || !self.nursery.is_old(cap, target) {
                                self.mark(
                                    target,
                                    &mut collection.mark_bits,
                                    &mut collection.pending,
                                    wl_ptr,
                                );
                            }
                        }
                        continue;
                    }
                    if slot.layout == MAP_LAYOUT {
                        if let Some(map_idx) = slot.extra.map_index()
                            && let Some(stored) = self.maps.get(map_idx)
                            && stored.len() > 0
                            && (stored.key_is_str() || stored.val_is_ref())
                        {
                            collection.map_trace = Some((map_idx, 0));
                        }
                        continue;
                    }
                    self.trace_record_refs(
                        slot_index,
                        collection.minor,
                        &mut collection.mark_bits,
                        &mut collection.pending,
                        wl_ptr,
                    );
                }
                if collection.pending == 0 && collection.map_trace.is_none() {
                    collection.phase = CollectionPhase::Sweep;
                    collection.cursor = 0;
                }
            }
            CollectionPhase::Sweep => {
                let mut word_index = collection.cursor;
                let cap = self.slots.len();
                let total_words = FreeBits::len(cap);
                let mut reclaimed_bytes = 0u64;
                // Skip up to 8 completely empty words per chunk to avoid
                // redundant checkpoint round-trips on sparse heaps.
                let mut skipped_empty = 0usize;
                while word_index < total_words && skipped_empty < 8 {
                    let base = word_index * 64;
                    let count = cap.saturating_sub(base).min(64);
                    let valid_mask = if count == 64 {
                        u64::MAX
                    } else {
                        (1u64 << count) - 1
                    };
                    let occupied_approx = (!self.free_bits.as_slice(cap)[word_index]) & valid_mask;
                    let candidates = if collection.minor {
                        occupied_approx & !self.nursery.word(cap, word_index)
                    } else {
                        occupied_approx
                    };
                    if candidates == 0 {
                        word_index += 1;
                        skipped_empty += 1;
                        continue;
                    }
                    let marked = collection.mark_bits[word_index];
                    let survived = candidates & marked;
                    if !collection.minor {
                        collection.retained += survived.count_ones() as usize;
                    }
                    self.nursery.promote_word(cap, word_index, survived);
                    let mut dead = candidates & !marked;
                    while dead != 0 {
                        let bit = dead.trailing_zeros() as usize;
                        dead &= dead - 1;
                        let slot_index = base + bit;
                        let slot = &mut self.slots[slot_index];
                        if !slot.occupied {
                            continue;
                        }
                        let extra = std::mem::replace(&mut slot.extra, SlotExtraHandle::NONE);
                        if let Some(overflow_idx) = extra.overflow_index() {
                            self.overflow.free_entry(&self.account, overflow_idx);
                        } else if let Some(buf_idx) = extra.buffer_index() {
                            if let Some(mut buffer) = self.buffers.remove(buf_idx) {
                                let buf_bytes = u64::from(buffer.charged_bytes);
                                self.buffer_bytes -= buffer.charged_bytes;
                                if recycled.is_none()
                                    && recycle_len != 0
                                    && buffer.is_owned_with_capacity(recycle_len)
                                    && buf_bytes == recycle_len as u64
                                {
                                    buffer.clear_if_owned();
                                    *recycled =
                                        Some(buffer.into_byte_buffer(self.identity, &self.account));
                                } else {
                                    drop(buffer.storage);
                                    reclaimed_bytes += buf_bytes;
                                }
                            }
                        } else if let Some(map_idx) = extra.map_index()
                            && let Some(stored) = self.maps.remove(map_idx)
                        {
                            let freed = release_map_nodes(stored.root);
                            self.map_bytes -= freed as u32;
                            reclaimed_bytes += freed;
                        }
                        slot.occupied = false;
                        slot.unique = 0;
                        if !collection.minor {
                            self.nursery.clear_old(cap, word_index, bit);
                        }
                        slot.generation =
                            advance_generation(slot.generation, self.wrap_generations);
                        self.allocated -= 1;
                        collection.reclaimed += 1;
                        if slot.generation == 0 {
                            self.retired += 1;
                        } else {
                            self.free_bits.as_mut_slice(cap)[word_index] |= 1u64 << bit;
                            self.free_hint = self.free_hint.min(slot_index as u16);
                        }
                    }
                    word_index += 1;
                    break;
                }
                collection.cursor = word_index;
                self.account.refund_bytes(reclaimed_bytes);
                if collection.cursor >= total_words {
                    if self.buffers.is_empty() && self.buffers.has_spare() {
                        self.buffers = BufferStorage::Empty;
                    }
                    if self.maps.is_empty() && self.maps.has_spare() {
                        self.maps = MapStorage::Empty;
                    }
                    if collection.minor {
                        self.minor_collections = self.minor_collections.saturating_add(1);
                        if collection.reclaimed > 0 {
                            self.collections = self.collections.saturating_add(1);
                        }
                        let retained = collection.before - collection.reclaimed;
                        #[cfg(feature = "transfer-probe")]
                        super::slot_probe::record_collection(
                            true,
                            collection.before,
                            retained,
                            collection.reclaimed,
                        );
                        return Some(CollectionStats {
                            before: collection.before,
                            retained,
                            reclaimed: collection.reclaimed,
                        });
                    }
                    let max_spare = usize::from(self.overflow.pool_live_count() > 0);
                    self.overflow.compact(
                        &self.account,
                        &mut self.slots,
                        self.schemas.as_slice(),
                        max_spare,
                    );
                    let reclaimed = collection.before - collection.retained;
                    if reclaimed > 0
                        && self.is_expanded()
                        && usize::from(self.allocated)
                            <= (self.slots.len() / 2).max(usize::from(self.min_capacity))
                    {
                        self.hibernate_needed = true;
                    }
                    self.collections = self.collections.saturating_add(1);
                    #[cfg(feature = "transfer-probe")]
                    super::slot_probe::record_collection(
                        false,
                        collection.before,
                        collection.retained,
                        reclaimed,
                    );
                    return Some(CollectionStats {
                        before: collection.before,
                        retained: collection.retained,
                        reclaimed,
                    });
                }
            }
        }
        None
    }

    pub(super) fn trace_record_refs(
        &mut self,
        index: usize,
        young_only: bool,
        mark_bits: &mut [u64; MARK_BITMAP_WORDS],
        pending: &mut usize,
        worklist: *mut u16,
    ) {
        let cap = self.slots.len();
        let schema = self.schemas[usize::from(self.slots[index].layout)];
        for (field, ty) in schema.fields[..schema.count].iter().enumerate() {
            if *ty == FieldType::Ref {
                let encoded = self.slot_field(&self.slots[index], field);
                let target = self.decode_reference(encoded).slot as usize;
                if !young_only || !self.nursery.is_old(cap, target) {
                    self.mark(target, mark_bits, pending, worklist);
                }
            }
        }
    }

    pub(super) fn mark(
        &mut self,
        index: usize,
        mark_bits: &mut [u64; MARK_BITMAP_WORDS],
        pending: &mut usize,
        worklist: *mut u16,
    ) {
        let word = index >> 6;
        let bit = 1u64 << (index & 63);
        if (mark_bits[word] & bit) == 0 {
            mark_bits[word] |= bit;
            self.slots[index].unique = 0;
            if !worklist.is_null() {
                // SAFETY: Each slot `< slots.len()` is marked at most once and `worklist` holds `>= slots.len()` entries.
                unsafe {
                    *worklist.add(*pending) = index as u16;
                }
                *pending += 1;
            }
        }
    }

    #[inline]
    pub(crate) fn has_worklist(&self) -> bool {
        self.worklist.is_some()
    }

    #[inline]
    pub(crate) fn drop_worklist(&mut self) {
        if let Some(ptr) = self.worklist.take() {
            let layout = std::alloc::Layout::array::<u16>(self.slots.len()).expect("worklist");
            // SAFETY: `worklist` was allocated via `allocate_array(self.slots.len(), 0u16)` and cleared before any resize.
            unsafe { std::alloc::dealloc(ptr.as_ptr().cast::<u8>(), layout) };
        }
    }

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
            let freed = release_map_nodes(stored.root);
            self.map_bytes -= freed as u32;
            self.account.refund_bytes(freed);
        }
        let wrap = self.wrap_generations;
        let retired = {
            let slot = &mut self.slots[idx];
            slot.occupied = false;
            slot.unique = 0;
            slot.generation = advance_generation(slot.generation, wrap);
            slot.generation == 0
        };
        self.allocated -= 1;
        if retired {
            self.retired += 1;
        } else {
            self.mark_slot_free(idx);
            self.free_hint = self.free_hint.min(idx as u16);
        }
    }
}
