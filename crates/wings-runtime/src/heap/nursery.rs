use super::*;

/// Tracks old-generation membership in a compact bitmap so every newly
/// allocated slot (whether from Rust or LLVM AOT inline allocation)
/// starts in the young generation with zero allocation-path overhead.
///
/// Because Wings business values are strictly immutable, old-generation
/// objects can never acquire references to young-generation objects. Minor GC
/// therefore requires no write barrier and stops tracing immediately upon
/// encountering an old-generation slot.
pub(super) struct Nursery {
    old_bits: FreeBits,
}

const _: () = assert!(std::mem::size_of::<Nursery>() == 8);

impl Nursery {
    pub(super) fn new(capacity: usize) -> Result<Self, String> {
        Ok(Self {
            old_bits: FreeBits::new_zeroed(capacity)?,
        })
    }

    #[inline]
    pub(super) fn release(&mut self, capacity: usize) {
        self.old_bits.release(capacity);
    }

    pub(super) fn prepare_grow(&self, old_cap: usize, new_cap: usize) -> Result<FreeBits, String> {
        let mut next = FreeBits::new_zeroed(new_cap)?;
        {
            let src = self.old_bits.as_slice(old_cap);
            next.as_mut_slice(new_cap)[..src.len()].copy_from_slice(src);
        }
        Ok(next)
    }

    pub(super) fn prepare_shrink(
        &self,
        old_cap: usize,
        target_cap: usize,
    ) -> Result<FreeBits, String> {
        let mut next = FreeBits::new_zeroed(target_cap)?;
        {
            let words = target_cap.div_ceil(64);
            let dst = next.as_mut_slice(target_cap);
            dst.copy_from_slice(&self.old_bits.as_slice(old_cap)[..words]);
            let tail_bits = target_cap & 63;
            if tail_bits != 0 {
                dst[words - 1] &= (1u64 << tail_bits) - 1;
            }
        }
        Ok(next)
    }

    pub(super) fn replace_bits(&mut self, old_cap: usize, bits: FreeBits) {
        self.old_bits.release(old_cap);
        self.old_bits = bits;
    }

    #[inline]
    pub(super) fn is_old(&self, cap: usize, slot: usize) -> bool {
        let word = slot >> 6;
        let bit = 1u64 << (slot & 63);
        (self.old_bits.as_slice(cap)[word] & bit) != 0
    }

    #[inline]
    pub(super) fn word(&self, cap: usize, word_index: usize) -> u64 {
        self.old_bits.as_slice(cap)[word_index]
    }

    #[inline]
    pub(super) fn promote_word(&mut self, cap: usize, word_index: usize, mask: u64) {
        self.old_bits.as_mut_slice(cap)[word_index] |= mask;
    }

    #[inline]
    pub(super) fn clear_old(&mut self, cap: usize, word_index: usize, bit: usize) {
        self.old_bits.as_mut_slice(cap)[word_index] &= !(1u64 << bit);
    }
}

impl RecordHeap {
    #[inline]
    pub fn minor_collections(&self) -> u64 {
        u64::from(self.minor_collections)
    }

    pub fn young_count(&self) -> usize {
        let cap = self.slots.len();
        let mut count = 0usize;
        for (word_index, &free_word) in self.free_bits.as_slice(cap).iter().enumerate() {
            let base = word_index * 64;
            let len = cap.saturating_sub(base).min(64);
            let valid_mask = if len == 64 {
                u64::MAX
            } else {
                (1u64 << len) - 1
            };
            let occupied = (!free_word) & valid_mask;
            let young = occupied & !self.nursery.word(cap, word_index);
            count += young.count_ones() as usize;
        }
        count
    }

    #[inline]
    pub fn has_young(&self) -> bool {
        let cap = self.slots.len();
        for (word_index, &free_word) in self.free_bits.as_slice(cap).iter().enumerate() {
            let base = word_index * 64;
            let len = cap.saturating_sub(base).min(64);
            let valid_mask = if len == 64 {
                u64::MAX
            } else {
                (1u64 << len) - 1
            };
            if ((!free_word) & valid_mask & !self.nursery.word(cap, word_index)) != 0 {
                return true;
            }
        }
        false
    }

    /// Performs a barrier-free generational minor collection over young slots
    /// only. Reachable young objects are promoted to the old generation;
    /// unreachable young objects and their side buffers are reclaimed immediately
    /// without traversing the old-generation graph.
    pub fn collect_minor(&mut self, roots: &ShadowRoots) -> Result<CollectionStats, String> {
        let mut recycled = None;
        self.collect_minor_recycling(roots, 0, &mut recycled)
    }

    pub(crate) fn collect_minor_recycling(
        &mut self,
        roots: &ShadowRoots,
        recycle_len: usize,
        recycled: &mut Option<ByteBuffer>,
    ) -> Result<CollectionStats, String> {
        if roots.heap != self.identity {
            return Err("shadow roots belong to a different heap".into());
        }
        self.collect_minor_slice(roots.active_slice(), recycle_len, recycled)
    }

    pub(crate) fn collect_minor_slice(
        &mut self,
        active_roots: &[u64],
        recycle_len: usize,
        recycled: &mut Option<ByteBuffer>,
    ) -> Result<CollectionStats, String> {
        let root_count = active_roots.len();
        for &encoded in active_roots {
            if encoded != 0 {
                self.import_reference(encoded)?;
            }
        }
        let before = usize::from(self.allocated);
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
        // Secure the worklist before draining spare buffers, for the same
        // reason as the major collection: the worklist is a native allocation
        // unaffected by account refunds, and an early exit (no young slots or
        // allocation failure) must not throw away recycled spare buffers for
        // a collection that never ran.
        if !self.has_young() {
            self.minor_collections = self.minor_collections.saturating_add(1);
            return Ok(CollectionStats {
                before,
                retained: before,
                reclaimed: 0,
            });
        }

        let cap = self.slots.len();
        let mut inline_worklist = [0u16; INLINE_WORKLIST_CAP];
        let mut emergency_worklist = None;
        let wl_ptr = if cap <= INLINE_WORKLIST_CAP {
            inline_worklist.as_mut_ptr()
        } else {
            if root_count > 0 && self.worklist.is_none() {
                if let Ok(worklist) = allocate_array(cap, 0u16) {
                    let ptr = Box::into_raw(worklist) as *mut u16;
                    self.worklist = std::ptr::NonNull::new(ptr);
                } else if let Some(guard) = oom_reserve::EmergencyWorklistGuard::try_acquire() {
                    emergency_worklist = Some(guard);
                } else {
                    return Ok(CollectionStats {
                        before,
                        retained: before,
                        reclaimed: 0,
                    });
                }
            }
            if let Some(emergency) = emergency_worklist.as_mut() {
                emergency.as_mut_ptr()
            } else {
                self.worklist
                    .map_or(std::ptr::null_mut(), std::ptr::NonNull::as_ptr)
            }
        };

        if let Some(spares) = self.spare_buffers.as_deref_mut() {
            let mut spare_bytes = 0u64;
            for spare in spares.drain(..) {
                #[cfg(feature = "transfer-probe")]
                super::spare_probe::record_drain(spare.charged_bytes as usize);
                spare_bytes += u64::from(spare.charged_bytes);
            }
            self.account.refund_bytes(spare_bytes);
        }

        let mut mark_bits = [0u64; MARK_BITMAP_WORDS];
        let mut pending = 0usize;

        for &encoded in active_roots {
            if encoded != 0 {
                let index = encoded as u32 as usize;
                if !self.nursery.is_old(cap, index) {
                    self.mark(index, &mut mark_bits, &mut pending, wl_ptr);
                }
            }
        }

        while pending > 0 {
            pending -= 1;
            let slot_index = usize::from(unsafe { *wl_ptr.add(pending) });
            let slot = &self.slots[slot_index];
            if matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT) {
                continue;
            }
            if slot.layout == INT_SLICE_LAYOUT {
                if slot.extra.is_none() {
                    let target = self.decode_reference(slot.inline_fields[0]).slot as usize;
                    if !self.nursery.is_old(cap, target) {
                        self.mark(target, &mut mark_bits, &mut pending, wl_ptr);
                    }
                }
                continue;
            }
            if slot.layout == MAP_LAYOUT {
                if let Some(map_idx) = slot.extra.map_index() {
                    let mut start = 0;
                    loop {
                        let (count, more) = self.trace_map_window(
                            map_idx,
                            start,
                            WORK_CHUNK,
                            true,
                            &mut mark_bits,
                            &mut pending,
                            wl_ptr,
                        );
                        if !more {
                            break;
                        }
                        start += count;
                    }
                }
                continue;
            }
            self.trace_record_refs(slot_index, true, &mut mark_bits, &mut pending, wl_ptr);
        }

        let mut reclaimed = 0usize;
        let mut reclaimed_bytes = 0u64;
        let total_words = FreeBits::len(cap);

        for (word_index, &marked) in mark_bits.iter().enumerate().take(total_words) {
            let base = word_index * 64;
            let count = cap.saturating_sub(base).min(64);
            let valid_mask = if count == 64 {
                u64::MAX
            } else {
                (1u64 << count) - 1
            };
            let occupied = (!self.free_bits.as_slice(cap)[word_index]) & valid_mask;
            let young = occupied & !self.nursery.word(cap, word_index);
            if young == 0 {
                continue;
            }
            let survived = young & marked;
            self.nursery.promote_word(cap, word_index, survived);

            let mut dead = young & !marked;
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
                            *recycled = Some(buffer.into_byte_buffer(self.identity, &self.account));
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
                slot.generation = advance_generation(slot.generation, self.wrap_generations);
                self.allocated -= 1;
                reclaimed += 1;
                if slot.generation == 0 {
                    self.retired += 1;
                } else {
                    self.free_bits.as_mut_slice(cap)[word_index] |= 1u64 << bit;
                    self.free_hint = self.free_hint.min(slot_index as u16);
                }
            }
        }

        self.account.refund_bytes(reclaimed_bytes);
        if self.buffers.is_empty() && self.buffers.has_spare() {
            self.buffers = BufferStorage::Empty;
        }
        if self.maps.is_empty() && self.maps.has_spare() {
            self.maps = MapStorage::Empty;
        }
        self.minor_collections = self.minor_collections.saturating_add(1);
        if reclaimed > 0 {
            self.collections = self.collections.saturating_add(1);
        }
        #[cfg(feature = "transfer-probe")]
        super::slot_probe::record_collection(true, before, before - reclaimed, reclaimed);
        Ok(CollectionStats {
            before,
            retained: before - reclaimed,
            reclaimed,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn minor_gc_reclaims_young_garbage_promotes_survivors_and_preserves_old_generation() {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();

        let mut heap = RecordHeap::new(&process, 16, 4).unwrap();
        let mut roots = ShadowRoots::new(&heap, 8).unwrap();
        let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
        let pair = heap
            .register_layout(&[FieldType::Int, FieldType::Ref])
            .unwrap();

        // Allocate a survivor and a temporary in the young generation.
        let kept_leaf = heap.allocate(leaf, &[RecordValue::Int(7)]).unwrap();
        let kept_rec = heap
            .allocate(pair, &[RecordValue::Int(42), RecordValue::Ref(kept_leaf)])
            .unwrap();
        let _dead_temp = heap.allocate(leaf, &[RecordValue::Int(99)]).unwrap();
        assert_eq!(heap.young_count(), 3);

        roots.replace(&[Some(kept_rec)]);
        let minor1 = heap.collect_minor(&roots).unwrap();
        assert_eq!(minor1.before, 3);
        assert_eq!(minor1.reclaimed, 1);
        assert_eq!(minor1.retained, 2);
        assert_eq!(heap.minor_collections(), 1);
        assert_eq!(heap.young_count(), 0);

        // Now drop `kept_rec` from roots; because it is promoted to old-gen,
        // another minor GC must NOT touch it, while still reclaiming new young garbage.
        roots.replace(&[]);
        let _dead_temp2 = heap.allocate(leaf, &[RecordValue::Int(100)]).unwrap();
        assert_eq!(heap.young_count(), 1);
        let minor2 = heap.collect_minor(&roots).unwrap();
        assert_eq!(minor2.reclaimed, 1);
        assert_eq!(minor2.retained, 2);
        assert_eq!(heap.get(kept_leaf, 0).unwrap(), RecordValue::Int(7));

        // Full major GC reclaims the unreachable old-generation objects.
        let major = heap.collect(&roots).unwrap();
        assert_eq!(major.reclaimed, 2);
        assert_eq!(major.retained, 0);
        assert_eq!(heap.young_count(), 0);
    }
}
