use super::*;

const INLINE_REMAP_CAP: usize = 1024;

/// Tiered slot-relocation table: stays stack-inline (2 KiB) for heaps up to
/// 1,024 slots and spills to a three-level-admitted `Vec<u32>` for larger heaps
/// so coroutine stack frames never grow with `MAX_RECORDS`.
#[allow(clippy::large_enum_variant)]
enum RemapTable {
    Inline([u16; INLINE_REMAP_CAP]),
    Heap {
        base: usize,
        entries: Vec<u32>,
        _charge: Reservation,
    },
}

impl RemapTable {
    fn new(account: &ResourceAccount, target_cap: usize, old_cap: usize) -> Option<Self> {
        if old_cap <= INLINE_REMAP_CAP {
            return Some(Self::Inline([0u16; INLINE_REMAP_CAP]));
        }
        let high_len = old_cap.saturating_sub(target_cap);
        let bytes = (high_len.saturating_mul(std::mem::size_of::<u32>())) as u64;
        let charge = account.reserve_bytes(bytes).ok()?;
        let mut entries = Vec::new();
        entries.try_reserve_exact(high_len).ok()?;
        entries.resize(high_len, 0);
        Some(Self::Heap {
            base: target_cap,
            entries,
            _charge: charge,
        })
    }

    #[inline]
    fn set(&mut self, src_idx: usize, dst_idx: usize) {
        match self {
            Self::Inline(arr) => arr[src_idx] = (dst_idx + 1) as u16,
            Self::Heap { base, entries, .. } => entries[src_idx - *base] = (dst_idx + 1) as u32,
        }
    }

    #[inline]
    fn get(&self, src_idx: usize) -> Option<usize> {
        let mapped = match self {
            Self::Inline(arr) => usize::from(arr[src_idx]),
            Self::Heap { base, entries, .. } => entries[src_idx - *base] as usize,
        };
        mapped.checked_sub(1)
    }
}

impl RecordHeap {
    /// Relocates live slots above the target shrunk capacity into free low slots
    /// while the actor is idle and `root` is the sole external reference.
    ///
    /// Slots already below `target_cap` are never moved. Returns `true` if any
    /// slot was relocated.
    pub(crate) fn compact_for_shrink(&mut self, root: &mut Option<HeapRef>) -> bool {
        let old_cap = self.slots.len();
        let min_cap = self.min_capacity();
        if old_cap <= min_cap || self.retired > 0 {
            return false;
        }
        // Compute the tightest capacity >= min_capacity that fits all live slots,
        // but only compact below the current capacity when it cuts the table by
        // at least half so steady-state growth does not thrash between handlers.
        let target_cap = (self.allocated as usize).max(min_cap);
        if target_cap >= old_cap || target_cap * 2 > old_cap {
            return false;
        }
        // Fast exit if no live slot sits at or above `target_cap`.
        if !self.slots[target_cap..old_cap]
            .iter()
            .any(|slot| slot.occupied)
        {
            return false;
        }
        // Count live maps holding heap references inside `HamtNodeRef` trees.
        // Single ref-map compaction needs no auxiliary set; multiple persistent
        // snapshots share HAMT subtrees and pre-reserve a visited set up front
        // so OOM aborts compaction before mutating any slot.
        let mut ref_maps = 0usize;
        for slot in self.slots.iter() {
            if slot.occupied
                && slot.layout == MAP_LAYOUT
                && let Some(map_idx) = slot.extra.map_index()
                && let Some(stored) = self.maps.get(map_idx)
                && stored.len() > 0
                && (stored.key_is_str() || stored.val_is_ref())
            {
                ref_maps += 1;
            }
        }

        self.compact_for_shrink_relocate(old_cap, target_cap, ref_maps, root)
    }

    /// Out-of-line relocation body so `AotHeap::hibernate` and the early-exit
    /// guards never reserve the remap table on the caller's stack frame.
    /// Each entry stores `dst_idx + 1` (`0` = unmoved), shrinking the table
    /// from 8 KiB (`[u64; 1024]`) to 2 KiB (`[u16; 1024]`) and reading the
    /// relocated generation directly from `self.slots[dst_idx].generation`.
    #[cold]
    #[inline(never)]
    fn compact_for_shrink_relocate(
        &mut self,
        old_cap: usize,
        target_cap: usize,
        ref_maps: usize,
        root: &mut Option<HeapRef>,
    ) -> bool {
        let (_visited_charge, mut visited_map_nodes) = if ref_maps >= 2 {
            let max_nodes =
                (self.map_bytes as usize / super::map_node::HAMT_NODE_HEADER_BYTES).max(1);
            let buckets = max_nodes
                .saturating_mul(8)
                .div_ceil(7)
                .max(8)
                .next_power_of_two();
            let est_bytes = (buckets.saturating_mul(std::mem::size_of::<usize>() + 1)) as u64;
            let Ok(charge) = self.account.reserve_bytes(est_bytes) else {
                return false;
            };
            let mut set = std::collections::HashSet::new();
            if set.try_reserve(max_nodes).is_err() {
                return false;
            }
            (Some(charge), Some(set))
        } else {
            (None, None)
        };
        let Some(mut remap) = RemapTable::new(&self.account, target_cap, old_cap) else {
            return false;
        };
        let mut dst_cursor = 0usize;
        let mut moved = false;

        for src_idx in target_cap..old_cap {
            if !self.slots[src_idx].occupied {
                continue;
            }
            let mut dst_idx = None;
            while dst_cursor < target_cap {
                let candidate = &self.slots[dst_cursor];
                if !candidate.occupied && candidate.generation != 0 {
                    dst_idx = Some(dst_cursor);
                    dst_cursor += 1;
                    break;
                }
                dst_cursor += 1;
            }
            let Some(dst_idx) = dst_idx else {
                break;
            };

            let src_slot = self.slots[src_idx];
            let dst_gen = self.slots[dst_idx].generation;
            self.slots[dst_idx] = Slot {
                inline_fields: src_slot.inline_fields,
                extra: src_slot.extra,
                generation: dst_gen,
                layout: src_slot.layout,
                occupied: true,
                unique: 0,
            };
            self.mark_slot_occupied(dst_idx);
            if self.nursery.is_old(old_cap, src_idx) {
                self.nursery
                    .promote_word(old_cap, dst_idx >> 6, 1u64 << (dst_idx & 63));
            }

            let src_mut = &mut self.slots[src_idx];
            src_mut.extra = SlotExtraHandle::NONE;
            src_mut.occupied = false;
            src_mut.unique = 0;
            if poisoning_enabled() {
                src_mut.poison_reclaimed();
            } else {
                src_mut.inline_fields = [0; INLINE_RECORD_FIELDS];
                src_mut.layout = 0;
            }
            self.nursery.clear_old(old_cap, src_idx >> 6, src_idx & 63);
            self.mark_slot_free(src_idx);

            debug_assert!(dst_idx < MAX_RECORDS);
            remap.set(src_idx, dst_idx);
            moved = true;
        }

        if !moved {
            return false;
        }

        #[inline]
        fn remap_encoded(
            remap: &RemapTable,
            slots: &[Slot],
            target_cap: usize,
            encoded: u64,
        ) -> Option<u64> {
            let target_slot = encoded as u32 as usize;
            if target_slot < target_cap {
                return None;
            }
            let dst_idx = remap.get(target_slot)?;
            Some((u64::from(slots[dst_idx].generation) << 32) | (dst_idx as u64))
        }

        // Rewrite internal record references and shared HAMT map references
        // pointing to relocated high slots.
        for idx in 0..target_cap {
            let slot = self.slots[idx];
            if !slot.occupied || matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT) {
                continue;
            }
            if slot.layout == MAP_LAYOUT {
                if ref_maps > 0
                    && let Some(map_idx) = slot.extra.map_index()
                    && let Some(stored) = self.maps.get(map_idx)
                {
                    let slots = &self.slots;
                    // SAFETY: `&mut self` grants exclusive ownership of every `StoredMap`
                    // and `HamtNodeRef` in this heap; `visited_map_nodes` prevents
                    // remapping any shared HAMT node more than once across snapshots.
                    unsafe {
                        stored.remap_refs_exclusive(&mut visited_map_nodes, &mut |encoded| {
                            remap_encoded(&remap, slots, target_cap, encoded)
                        });
                    }
                }
                continue;
            }
            if slot.layout == INT_SLICE_LAYOUT {
                if slot.extra.is_none()
                    && let Some(new_encoded) =
                        remap_encoded(&remap, &self.slots, target_cap, slot.inline_fields[0])
                {
                    self.slots[idx].inline_fields[0] = new_encoded;
                }
                continue;
            }
            let schema = self.schemas[usize::from(slot.layout)];
            for (field, ty) in schema.fields[..schema.count].iter().enumerate() {
                if *ty != FieldType::Ref {
                    continue;
                }
                let encoded = self.slot_field(&self.slots[idx], field);
                if let Some(new_encoded) = remap_encoded(&remap, &self.slots, target_cap, encoded) {
                    if field < INLINE_RECORD_FIELDS {
                        self.slots[idx].inline_fields[field] = new_encoded;
                    } else {
                        let ov_idx = self.slots[idx]
                            .extra
                            .overflow_index()
                            .expect("wide record overflow handle");
                        self.overflow.get_mut(ov_idx)[field - INLINE_RECORD_FIELDS] = new_encoded;
                    }
                }
            }
        }

        // If any unmoved map slot stayed at `>= target_cap` (e.g. exhausted low
        // generations), remap its references to moved high slots too.
        if ref_maps > 0 {
            for idx in target_cap..old_cap {
                let slot = self.slots[idx];
                if slot.occupied
                    && slot.layout == MAP_LAYOUT
                    && let Some(map_idx) = slot.extra.map_index()
                    && let Some(stored) = self.maps.get(map_idx)
                {
                    let slots = &self.slots;
                    // SAFETY: Same exclusive `&mut self` ownership invariant.
                    unsafe {
                        stored.remap_refs_exclusive(&mut visited_map_nodes, &mut |encoded| {
                            remap_encoded(&remap, slots, target_cap, encoded)
                        });
                    }
                }
            }
        }

        if let Some(committed) = root.as_mut() {
            let target_slot = committed.slot as usize;
            if target_slot >= target_cap
                && let Some(dst_idx) = remap.get(target_slot)
            {
                *committed = HeapRef {
                    heap: committed.heap,
                    slot: dst_idx as u32,
                    generation: self.slots[dst_idx].generation,
                };
            }
        }
        self.free_hint = 0;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_for_shrink_relocates_high_live_graph_and_shrinks_slots() {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();

        let mut heap = RecordHeap::new_elastic(&process, 8, 64, 4).unwrap();
        let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
        let pair = heap
            .register_layout(&[FieldType::Int, FieldType::Ref])
            .unwrap();
        let mut roots = ShadowRoots::new(&heap, 8).unwrap();

        // Fill low slots with dead temporaries to expand capacity to 32.
        for i in 0..20 {
            let _ = heap.allocate(leaf, &[RecordValue::Int(i)]).unwrap();
        }
        assert_eq!(heap.stats().capacity, 32);

        // Allocate the surviving graph at high slot indices (>= 20).
        let child = heap.allocate(leaf, &[RecordValue::Int(999)]).unwrap();
        let parent = heap
            .allocate(pair, &[RecordValue::Int(42), RecordValue::Ref(child)])
            .unwrap();
        assert!(child.slot >= 20);
        assert!(parent.slot >= 20);

        roots.replace(&[Some(parent)]);
        let stats = heap.collect(&roots).unwrap();
        roots.replace(&[]);
        assert_eq!(stats.retained, 2);

        // Without compaction, high live slots pin the table at 32.
        let mut committed = Some(parent);
        assert!(heap.compact_for_shrink(&mut committed));
        assert!(heap.shrink_idle().unwrap());
        assert_eq!(heap.stats().capacity, 8);
        assert_eq!(heap.stats().allocated, 2);

        let new_parent = committed.unwrap();
        assert!(new_parent.slot < 8);
        assert_eq!(heap.get(new_parent, 0).unwrap(), RecordValue::Int(42));
        let RecordValue::Ref(new_child) = heap.get(new_parent, 1).unwrap() else {
            panic!("expected ref field");
        };
        assert_eq!(new_parent.slot, 1);
        assert_eq!(new_child.slot, 0);
        assert_eq!(heap.get(new_child, 0).unwrap(), RecordValue::Int(999));

        drop((roots, heap, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn compact_for_shrink_rewrites_overflow_and_low_slot_refs_to_slot_zero() {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();

        let mut heap = RecordHeap::new_elastic(&process, 8, 64, 4).unwrap();
        let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
        // 4 fields -> fields 2 and 3 live in overflow storage.
        let wide = heap
            .register_layout(&[
                FieldType::Int,
                FieldType::Ref,
                FieldType::Ref,
                FieldType::Ref,
            ])
            .unwrap();
        let mut roots = ShadowRoots::new(&heap, 8).unwrap();

        // Keep one live low slot at index 1 so slot 0 is free and receives the
        // first relocated high slot.
        let _dead0 = heap.allocate(leaf, &[RecordValue::Int(0)]).unwrap();
        let low_leaf = heap.allocate(leaf, &[RecordValue::Int(111)]).unwrap();
        assert_eq!(low_leaf.slot, 1);
        for i in 2..20 {
            let _ = heap.allocate(leaf, &[RecordValue::Int(i)]).unwrap();
        }
        assert_eq!(heap.stats().capacity, 32);

        let high_a = heap.allocate(leaf, &[RecordValue::Int(222)]).unwrap();
        let high_b = heap.allocate(leaf, &[RecordValue::Int(333)]).unwrap();
        let parent = heap
            .allocate(
                wide,
                &[
                    RecordValue::Int(7),
                    RecordValue::Ref(low_leaf),
                    RecordValue::Ref(high_a),
                    RecordValue::Ref(high_b),
                ],
            )
            .unwrap();
        assert!(high_a.slot >= 20 && high_b.slot >= 20 && parent.slot >= 20);

        roots.replace(&[Some(parent)]);
        let stats = heap.collect(&roots).unwrap();
        roots.replace(&[]);
        assert_eq!(stats.retained, 4);

        let mut committed = Some(parent);
        assert!(heap.compact_for_shrink(&mut committed));
        assert!(heap.shrink_idle().unwrap());
        assert_eq!(heap.stats().capacity, 8);
        assert_eq!(heap.stats().allocated, 4);

        let new_parent = committed.unwrap();
        assert!(new_parent.slot < 8);
        assert_eq!(heap.get(new_parent, 0).unwrap(), RecordValue::Int(7));
        let RecordValue::Ref(r1) = heap.get(new_parent, 1).unwrap() else {
            panic!("expected inline ref");
        };
        let RecordValue::Ref(r2) = heap.get(new_parent, 2).unwrap() else {
            panic!("expected overflow ref 2");
        };
        let RecordValue::Ref(r3) = heap.get(new_parent, 3).unwrap() else {
            panic!("expected overflow ref 3");
        };
        assert_eq!(r1, low_leaf);
        assert_eq!(r2.slot, 0);
        assert_eq!(heap.get(r1, 0).unwrap(), RecordValue::Int(111));
        assert_eq!(heap.get(r2, 0).unwrap(), RecordValue::Int(222));
        assert_eq!(heap.get(r3, 0).unwrap(), RecordValue::Int(333));

        drop((roots, heap, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn compact_for_shrink_remaps_shared_hamt_string_and_ref_maps_across_versions_and_gc() {
        use super::map::{MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry, MapHashSeed, hash_str_key};

        let limits = Resources {
            bytes: 8 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();

        let alloc_str = |heap: &mut RecordHeap, text: &str| -> HeapRef {
            let mut raw = heap.prepare_bytes(text.len()).unwrap();
            raw.as_mut_vec().extend_from_slice(text.as_bytes());
            let mut buf = Some(raw);
            let mut cursor = 0usize;
            loop {
                if let Some(r) = heap
                    .allocate_string_chunk(&mut buf, text.chars().count(), &mut cursor)
                    .unwrap()
                {
                    return r;
                }
            }
        };
        let hash_str = |text: &str| hash_str_key(MapHashSeed::from_u64(0), text.as_bytes());
        let insert_str_ref = |heap: &mut RecordHeap,
                              current: Option<HeapRef>,
                              key_text: &str,
                              val_ref: HeapRef|
         -> HeapRef {
            let k_ref = alloc_str(heap, key_text);
            let flags = MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF;
            let next = {
                let empty = StoredMap::empty(flags);
                let base = current.map(|r| heap.map(r).unwrap()).unwrap_or(&empty);
                let mut eq = |left: u64, right: u64| {
                    let lr = heap.import_reference(left).map_err(|_| 1u32)?;
                    let rr = heap.import_reference(right).map_err(|_| 1u32)?;
                    Ok(heap.string_bytes(lr).map_err(|_| 1u32)?
                        == heap.string_bytes(rr).map_err(|_| 1u32)?)
                };
                PreparedMap::from_insert(
                    base,
                    MapEntry {
                        hash: hash_str(key_text),
                        key: k_ref.encoded(),
                        value: val_ref.encoded(),
                    },
                    &process,
                    &mut eq,
                )
                .unwrap()
            };
            let mut pending = Some(next);
            let mut cursor = 0usize;
            loop {
                if let Some(r) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
                    return r;
                }
            }
        };

        // Part 1: Single small str->ref map at high slot shrinks 512 -> 8 (freeing >95% table).
        {
            let mut heap = RecordHeap::new_elastic(&process, 8, 512, 4).unwrap();
            let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
            let mut roots = ShadowRoots::new(&heap, 8).unwrap();
            for i in 0..400 {
                let _ = heap.allocate(leaf, &[RecordValue::Int(i)]).unwrap();
            }
            assert_eq!(heap.stats().capacity, 512);
            let v_ref = heap.allocate(leaf, &[RecordValue::Int(777)]).unwrap();
            let map_ref = insert_str_ref(&mut heap, None, "sole-key", v_ref);
            assert!(map_ref.slot >= 400);

            roots.replace(&[Some(map_ref)]);
            let _ = heap.collect(&roots).unwrap();
            roots.replace(&[]);

            let before_bytes = process.used().bytes;
            let mut committed = Some(map_ref);
            assert!(heap.compact_for_shrink(&mut committed));
            assert!(heap.shrink_idle().unwrap());
            assert_eq!(heap.stats().capacity, 8);
            assert!(before_bytes - process.used().bytes >= 16_000);

            let shrunk_map = committed.unwrap();
            assert!(shrunk_map.slot < 8);
            let probe_k = alloc_str(&mut heap, "sole-key");
            let found = {
                let mut eq = |l: u64, r: u64| {
                    let lr = heap.import_reference(l).map_err(|_| 1u32)?;
                    let rr = heap.import_reference(r).map_err(|_| 1u32)?;
                    Ok(heap.string_bytes(lr).map_err(|_| 1u32)?
                        == heap.string_bytes(rr).map_err(|_| 1u32)?)
                };
                heap.map(shrunk_map)
                    .unwrap()
                    .lookup(hash_str("sole-key"), probe_k.encoded(), &mut eq)
                    .unwrap()
                    .unwrap()
            };
            let found_ref = heap.import_reference(found).unwrap();
            assert_eq!(heap.get(found_ref, 0).unwrap(), RecordValue::Int(777));
            drop((roots, heap));
        }

        // Part 2: Two persistent map versions sharing HAMT Branch subtrees at high slots.
        {
            let mut heap = RecordHeap::new_elastic(&process, 8, 512, 4).unwrap();
            let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
            let pair = heap
                .register_layout(&[FieldType::Ref, FieldType::Ref])
                .unwrap();
            let mut roots = ShadowRoots::new(&heap, 16).unwrap();
            for i in 0..380 {
                let _ = heap.allocate(leaf, &[RecordValue::Int(i)]).unwrap();
            }
            assert_eq!(heap.stats().capacity, 512);

            let mut v1: Option<HeapRef> = None;
            for i in 0..24i64 {
                let val = heap.allocate(leaf, &[RecordValue::Int(i * 10)]).unwrap();
                v1 = Some(insert_str_ref(&mut heap, v1, &format!("k-{i:02}"), val));
            }
            let v1 = v1.unwrap();
            assert!(v1.slot >= 380);

            // Derive v2 sharing most HAMT branches with v1 while updating 3 keys and adding 2.
            let mut v2 = v1;
            for i in [0i64, 11, 23] {
                let val = heap.allocate(leaf, &[RecordValue::Int(1000 + i)]).unwrap();
                v2 = insert_str_ref(&mut heap, Some(v2), &format!("k-{i:02}"), val);
            }
            for i in [24i64, 25] {
                let val = heap.allocate(leaf, &[RecordValue::Int(2000 + i)]).unwrap();
                v2 = insert_str_ref(&mut heap, Some(v2), &format!("k-{i:02}"), val);
            }
            let both = heap
                .allocate(pair, &[RecordValue::Ref(v1), RecordValue::Ref(v2)])
                .unwrap();

            roots.replace(&[Some(both)]);
            let _ = heap.collect(&roots).unwrap();
            roots.replace(&[]);
            assert_eq!(heap.stats().capacity, 512);

            let mut committed = Some(both);
            assert!(heap.compact_for_shrink(&mut committed));
            assert!(heap.shrink_idle().unwrap());
            assert!(heap.stats().capacity <= 128);

            let verify_both = |heap: &mut RecordHeap, root_pair: HeapRef| {
                let RecordValue::Ref(m1) = heap.get(root_pair, 0).unwrap() else {
                    panic!("expected v1 map ref");
                };
                let RecordValue::Ref(m2) = heap.get(root_pair, 1).unwrap() else {
                    panic!("expected v2 map ref");
                };
                let lookup_val =
                    |heap: &mut RecordHeap, map_r: HeapRef, key: &str| -> Option<i64> {
                        let probe_k = alloc_str(heap, key);
                        let found = {
                            let mut eq = |l: u64, r: u64| {
                                let lr = heap.import_reference(l).map_err(|_| 1u32)?;
                                let rr = heap.import_reference(r).map_err(|_| 1u32)?;
                                Ok(heap.string_bytes(lr).map_err(|_| 1u32)?
                                    == heap.string_bytes(rr).map_err(|_| 1u32)?)
                            };
                            heap.map(map_r)
                                .unwrap()
                                .lookup(hash_str(key), probe_k.encoded(), &mut eq)
                                .unwrap()
                        }?;
                        let vr = heap.import_reference(found).unwrap();
                        let RecordValue::Int(n) = heap.get(vr, 0).unwrap() else {
                            panic!("expected int leaf");
                        };
                        Some(n)
                    };
                for i in 0..24i64 {
                    let k = format!("k-{i:02}");
                    assert_eq!(lookup_val(heap, m1, &k), Some(i * 10), "v1 mismatch {k}");
                    let expected_v2 = if matches!(i, 0 | 11 | 23) {
                        1000 + i
                    } else {
                        i * 10
                    };
                    assert_eq!(
                        lookup_val(heap, m2, &k),
                        Some(expected_v2),
                        "v2 mismatch {k}"
                    );
                }
                assert_eq!(lookup_val(heap, m1, "k-24"), None);
                assert_eq!(lookup_val(heap, m2, "k-24"), Some(2024));
                assert_eq!(lookup_val(heap, m2, "k-25"), Some(2025));
            };

            let new_both = committed.unwrap();
            verify_both(&mut heap, new_both);

            // Run a post-compaction Major GC and re-verify every key/value in both versions.
            roots.replace(&[Some(new_both)]);
            let _ = heap.collect(&roots).unwrap();
            roots.replace(&[]);
            verify_both(&mut heap, new_both);

            drop((roots, heap));
        }

        drop((process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
