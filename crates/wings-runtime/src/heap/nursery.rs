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

    #[inline]
    pub(crate) fn record_collection(&mut self) {
        self.collections = self.collections.saturating_add(1);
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

    #[inline]
    pub fn has_old(&self) -> bool {
        let cap = self.slots.len();
        for (word_index, &free_word) in self.free_bits.as_slice(cap).iter().enumerate() {
            let base = word_index * 64;
            let len = cap.saturating_sub(base).min(64);
            let valid_mask = if len == 64 {
                u64::MAX
            } else {
                (1u64 << len) - 1
            };
            if ((!free_word) & valid_mask & self.nursery.word(cap, word_index)) != 0 {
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
        let mut collection = self.begin_minor_collection_slice(active_roots)?;
        loop {
            if let Some(stats) = self.collect_chunk_recycling_slice(
                active_roots,
                &mut collection,
                recycle_len,
                recycled,
            ) {
                return Ok(stats);
            }
        }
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
