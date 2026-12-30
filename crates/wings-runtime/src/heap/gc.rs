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

    pub(crate) fn begin_major_collection_slice(
        &self,
        active_roots: &[u64],
    ) -> Result<Collection, String> {
        self.begin_collection_slice(active_roots, false)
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
        if torture_enabled() {
            self.audit_consistency_slice(active_roots)
                .expect("heap invariant violated before GC");
        }
        let mark_bits = oom_reserve::MarkBits::new(self.slots.len());
        Ok(Collection {
            minor,
            phase: CollectionPhase::Roots,
            cursor: 0,
            pending: 0,
            before: self.allocated as usize,
            retained: 0,
            reclaimed: 0,
            mark_bits,
            inline_worklist: [0; INLINE_WORKLIST_CAP],
            emergency_worklist: None,
            worklist_overflowed: false,
            rescan_found: false,
            map_trace: None,
        })
    }

    pub(crate) fn collect_chunk(
        &mut self,
        roots: &ShadowRoots,
        collection: &mut Collection,
    ) -> Option<CollectionStats> {
        self.collect_chunk_recycling_slice(roots.active_slice(), collection, 0, &mut None)
    }

    #[inline]
    fn active_worklist(
        worklist: Option<std::ptr::NonNull<u32>>,
        cap: usize,
        collection: &mut Collection,
    ) -> (*mut u32, usize) {
        if cap <= INLINE_WORKLIST_CAP {
            (collection.inline_worklist.as_mut_ptr(), INLINE_WORKLIST_CAP)
        } else if let Some(emergency) = collection.emergency_worklist.as_mut() {
            (emergency.as_mut_ptr(), oom_reserve::EMERGENCY_WORKLIST_CAP)
        } else {
            (
                worklist.map_or(std::ptr::null_mut(), std::ptr::NonNull::as_ptr),
                cap,
            )
        }
    }

    pub(crate) fn collect_chunk_recycling_slice(
        &mut self,
        active_roots: &[u64],
        collection: &mut Collection,
        recycle_len: usize,
        recycled: &mut Option<ByteBuffer>,
    ) -> Option<CollectionStats> {
        if collection.mark_bits.is_unavailable() {
            return Some(CollectionStats {
                before: collection.before,
                retained: collection.before,
                reclaimed: 0,
            });
        }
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
                    if collection.minor && !self.has_young() {
                        self.minor_collections = self.minor_collections.saturating_add(1);
                        return Some(CollectionStats {
                            before: collection.before,
                            retained: collection.before,
                            reclaimed: 0,
                        });
                    }
                    let cap = self.slots.len();
                    if root_count > 0
                        && cap > INLINE_WORKLIST_CAP
                        && self.worklist.is_none()
                        && collection.emergency_worklist.is_none()
                    {
                        match allocate_array(cap, 0u32) {
                            Ok(worklist) => {
                                let ptr = Box::into_raw(worklist) as *mut u32;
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
                let cap = self.slots.len();
                let (wl_ptr, wl_cap) = Self::active_worklist(self.worklist, cap, collection);
                let end = (collection.cursor + WORK_CHUNK).min(root_count);
                let marks = collection.mark_bits.as_mut_slice();
                for &encoded in &active_roots[collection.cursor..end] {
                    if encoded != 0 {
                        let index = encoded as u32 as usize;
                        if !collection.minor || !self.nursery.is_old(cap, index) {
                            self.mark(
                                index,
                                &mut super::map::MarkState {
                                    marks,
                                    pending: &mut collection.pending,
                                    worklist: wl_ptr,
                                    worklist_cap: wl_cap,
                                    overflowed: &mut collection.worklist_overflowed,
                                },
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
                let cap = self.slots.len();
                let (wl_ptr, wl_cap) = Self::active_worklist(self.worklist, cap, collection);
                let marks = collection.mark_bits.as_mut_slice();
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
                            &mut super::map::MarkState {
                                marks,
                                pending: &mut collection.pending,
                                worklist: wl_ptr,
                                worklist_cap: wl_cap,
                                overflowed: &mut collection.worklist_overflowed,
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
                    // SAFETY: `pending` was pushed by `mark` onto a non-null worklist of len `wl_cap`.
                    let slot_index = unsafe { *wl_ptr.add(collection.pending) } as usize;
                    self.trace_marked_slot(
                        slot_index,
                        collection.minor,
                        &mut collection.map_trace,
                        &mut super::map::MarkState {
                            marks,
                            pending: &mut collection.pending,
                            worklist: wl_ptr,
                            worklist_cap: wl_cap,
                            overflowed: &mut collection.worklist_overflowed,
                        },
                    );
                }
                if collection.pending == 0 && collection.map_trace.is_none() {
                    if collection.worklist_overflowed {
                        collection.worklist_overflowed = false;
                        collection.rescan_found = false;
                        collection.phase = CollectionPhase::Rescan;
                        collection.cursor = 0;
                    } else {
                        collection.phase = CollectionPhase::Sweep;
                        collection.cursor = 0;
                    }
                }
            }
            CollectionPhase::Rescan => {
                // Bounded fallback when the emergency OOM worklist filled up:
                // scan marked slots (and any in-flight map entries) in chunks,
                // pushing newly discovered descendants onto the worklist until
                // a full pass finds nothing new.
                let cap = self.slots.len();
                let total_words = FreeBits::len(cap);
                let (wl_ptr, wl_cap) = Self::active_worklist(self.worklist, cap, collection);
                let marks = collection.mark_bits.as_mut_slice();
                if let Some((map_idx, entry_idx)) = collection.map_trace {
                    let prev_pending = collection.pending;
                    let prev_overflow = collection.worklist_overflowed;
                    let (count, more) = self.trace_map_window(
                        super::map::MapTraceWindow {
                            map_index: map_idx,
                            start: entry_idx,
                            limit: WORK_CHUNK,
                            young_only: collection.minor,
                        },
                        &mut super::map::MarkState {
                            marks,
                            pending: &mut collection.pending,
                            worklist: wl_ptr,
                            worklist_cap: wl_cap,
                            overflowed: &mut collection.worklist_overflowed,
                        },
                    );
                    collection.map_trace = more.then_some((map_idx, entry_idx + count));
                    if collection.pending > prev_pending
                        || (collection.worklist_overflowed && !prev_overflow)
                    {
                        collection.rescan_found = true;
                    }
                    if collection.pending >= wl_cap {
                        collection.worklist_overflowed = true;
                        collection.phase = CollectionPhase::Trace;
                    }
                    return None;
                }
                let mut steps = 0usize;
                while collection.cursor < cap && steps < WORK_CHUNK {
                    let word_idx = collection.cursor >> 6;
                    if word_idx >= total_words {
                        collection.cursor = cap;
                        break;
                    }
                    let bit_off = collection.cursor & 63;
                    let remaining_word = marks[word_idx] >> bit_off;
                    if remaining_word == 0 {
                        collection.cursor = ((word_idx + 1) << 6).min(cap);
                        steps += 1;
                        continue;
                    }
                    let slot_index = collection.cursor + remaining_word.trailing_zeros() as usize;
                    collection.cursor = slot_index + 1;
                    if slot_index >= cap {
                        break;
                    }
                    steps += 1;
                    let prev_pending = collection.pending;
                    let prev_overflow = collection.worklist_overflowed;
                    self.trace_marked_slot(
                        slot_index,
                        collection.minor,
                        &mut collection.map_trace,
                        &mut super::map::MarkState {
                            marks,
                            pending: &mut collection.pending,
                            worklist: wl_ptr,
                            worklist_cap: wl_cap,
                            overflowed: &mut collection.worklist_overflowed,
                        },
                    );
                    if collection.pending > prev_pending
                        || (collection.worklist_overflowed && !prev_overflow)
                    {
                        collection.rescan_found = true;
                    }
                    if collection.pending >= wl_cap {
                        // Worklist filled again: drain it in `Trace` then resume rescan.
                        collection.worklist_overflowed = true;
                        collection.phase = CollectionPhase::Trace;
                        return None;
                    }
                    if collection.map_trace.is_some() {
                        return None;
                    }
                }
                if collection.cursor >= cap {
                    if collection.pending > 0 {
                        collection.phase = CollectionPhase::Trace;
                    } else if collection.worklist_overflowed || collection.rescan_found {
                        collection.worklist_overflowed = false;
                        collection.rescan_found = false;
                        collection.cursor = 0;
                    } else {
                        collection.phase = CollectionPhase::Sweep;
                        collection.cursor = 0;
                    }
                }
            }
            CollectionPhase::Sweep => {
                if self.maps.has_deferred() {
                    let local_freed = self
                        .maps
                        .drain_deferred(super::map::MAP_RELEASE_CHUNK, &self.account);
                    self.map_bytes = self.map_bytes.saturating_sub(local_freed as u32);
                    return None;
                }
                let mut word_index = collection.cursor;
                let cap = self.slots.len();
                let total_words = FreeBits::len(cap);
                let mut reclaimed_bytes = 0u64;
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
                    let marked = collection.mark_bits.as_slice()[word_index];
                    let survived = candidates & marked;
                    if !collection.minor {
                        collection.retained += survived.count_ones() as usize;
                    }
                    self.nursery.promote_word(cap, word_index, survived);
                    let wrap = self.wrap_generations();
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
                            let local_freed = self.maps.release_root_chunked(
                                stored.root,
                                super::map::MAP_RELEASE_CHUNK,
                                &self.account,
                            );
                            self.map_bytes = self.map_bytes.saturating_sub(local_freed as u32);
                        }
                        slot.occupied = false;
                        slot.unique = 0;
                        slot.poison_if_checked();
                        if !collection.minor {
                            self.nursery.clear_old(cap, word_index, bit);
                        }
                        slot.generation = advance_generation(slot.generation, wrap);
                        self.allocated -= 1;
                        collection.reclaimed += 1;
                        if slot.generation == 0 {
                            self.retired += 1;
                        } else {
                            self.free_bits.as_mut_slice(cap)[word_index] |= 1u64 << bit;
                            self.free_hint = self.free_hint.min(slot_index as u32);
                        }
                    }
                    word_index += 1;
                    break;
                }
                collection.cursor = word_index;
                self.account.refund_bytes(reclaimed_bytes);
                if collection.cursor >= total_words && !self.maps.has_deferred() {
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
                        if torture_enabled() {
                            self.audit_consistency_slice(active_roots)
                                .expect("heap invariant violated after minor GC");
                        }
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
                        && (self.allocated as usize)
                            <= (self.slots.len() / 2).max(self.min_capacity())
                    {
                        self.set_hibernate_needed(true);
                    }
                    self.collections = self.collections.saturating_add(1);
                    if torture_enabled() {
                        self.audit_consistency_slice(active_roots)
                            .expect("heap invariant violated after major GC");
                    }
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

    fn trace_marked_slot(
        &mut self,
        slot_index: usize,
        young_only: bool,
        map_trace: &mut Option<(u32, usize)>,
        state: &mut super::map::MarkState<'_>,
    ) {
        let cap = self.slots.len();
        let slot = &self.slots[slot_index];
        if matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT) {
            return;
        }
        if slot.layout == INT_SLICE_LAYOUT {
            if slot.extra.is_none() {
                let target = self.decode_reference(slot.inline_fields[0]).slot as usize;
                if !young_only || !self.nursery.is_old(cap, target) {
                    self.mark(target, state);
                }
            }
            return;
        }
        if slot.layout == MAP_LAYOUT {
            if let Some(map_idx) = slot.extra.map_index()
                && let Some(stored) = self.maps.get(map_idx)
                && stored.len() > 0
                && (stored.key_is_str() || stored.val_is_ref())
            {
                *map_trace = Some((map_idx, 0));
            }
            return;
        }
        let schema = self.schemas[usize::from(slot.layout)];
        for (field, ty) in schema.fields[..schema.count].iter().enumerate() {
            if *ty == FieldType::Ref {
                let encoded = self.slot_field(&self.slots[slot_index], field);
                let target = self.decode_reference(encoded).slot as usize;
                if !young_only || !self.nursery.is_old(cap, target) {
                    self.mark(target, state);
                }
            }
        }
    }

    pub(super) fn mark(&mut self, index: usize, state: &mut super::map::MarkState<'_>) {
        let word = index >> 6;
        let bit = 1u64 << (index & 63);
        if (state.marks[word] & bit) == 0 {
            state.marks[word] |= bit;
            self.slots[index].unique = 0;
            if !state.worklist.is_null() {
                if *state.pending < state.worklist_cap {
                    // SAFETY: `*state.pending < state.worklist_cap` and `worklist` has `worklist_cap` slots.
                    unsafe {
                        *state.worklist.add(*state.pending) = index as u32;
                    }
                    *state.pending += 1;
                } else {
                    *state.overflowed = true;
                }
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
            let layout = std::alloc::Layout::array::<u32>(self.slots.len()).expect("worklist");
            // SAFETY: `worklist` was allocated via `allocate_array(self.slots.len(), 0u32)` and cleared before any resize.
            unsafe { std::alloc::dealloc(ptr.as_ptr().cast::<u8>(), layout) };
        }
    }
}
