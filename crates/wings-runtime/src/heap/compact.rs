use super::*;

impl RecordHeap {
    /// Relocates live slots above the target shrunk capacity into free low slots
    /// while the actor is idle and `root` is the sole external reference.
    ///
    /// Slots already below `target_cap` are never moved. Returns `true` if any
    /// slot was relocated.
    pub(crate) fn compact_for_shrink(&mut self, root: &mut Option<HeapRef>) -> bool {
        let old_cap = self.slots.len();
        let min_cap = usize::from(self.min_capacity);
        if old_cap <= min_cap || self.retired > 0 {
            return false;
        }
        // Compute the tightest capacity >= min_capacity that fits all live slots,
        // but only compact below the current capacity when it cuts the table by
        // at least half so steady-state growth does not thrash between handlers.
        let target_cap = usize::from(self.allocated).max(min_cap);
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
        // Skip relocation if any live map holds heap references inside shared
        // `Arc<HamtNode>` trees.
        for slot in self.slots.iter() {
            if slot.occupied && slot.layout == MAP_LAYOUT {
                if let Some(map_idx) = slot.extra.map_index() {
                    if let Some(stored) = self.maps.get(map_idx) {
                        if stored.len() > 0 && (stored.key_is_str() || stored.val_is_ref()) {
                            return false;
                        }
                    }
                }
            }
        }

        let mut remap = [0u64; MAX_RECORDS];
        let mut dst_cursor = 0usize;
        let mut moved = false;

        for (src_idx, remap_slot) in remap.iter_mut().enumerate().take(old_cap).skip(target_cap) {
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
            src_mut.inline_fields = [0; INLINE_RECORD_FIELDS];
            src_mut.extra = SlotExtraHandle::NONE;
            src_mut.layout = 0;
            src_mut.occupied = false;
            src_mut.unique = 0;
            self.nursery.clear_old(old_cap, src_idx >> 6, src_idx & 63);
            self.mark_slot_free(src_idx);

            *remap_slot = (u64::from(dst_gen) << 32) | (dst_idx as u64);
            moved = true;
        }

        if !moved {
            return false;
        }

        // Rewrite internal record references pointing to relocated high slots.
        for idx in 0..target_cap {
            let slot = self.slots[idx];
            if !slot.occupied || matches!(slot.layout, BYTES_LAYOUT | STRING_LAYOUT | MAP_LAYOUT) {
                continue;
            }
            if slot.layout == INT_SLICE_LAYOUT {
                if slot.extra.is_none() {
                    let target_slot = slot.inline_fields[0] as u32 as usize;
                    let new_encoded = remap[target_slot];
                    if new_encoded != 0 {
                        self.slots[idx].inline_fields[0] = new_encoded;
                    }
                }
                continue;
            }
            let schema = self.schemas[usize::from(slot.layout)];
            for (field, ty) in schema.fields[..schema.count].iter().enumerate() {
                if *ty != FieldType::Ref {
                    continue;
                }
                let encoded = self.slot_field(&self.slots[idx], field);
                let target_slot = encoded as u32 as usize;
                let new_encoded = remap[target_slot];
                if new_encoded != 0 {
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

        if let Some(committed) = root.as_mut() {
            let new_encoded = remap[committed.slot as usize];
            if new_encoded != 0 {
                *committed = self.decode_reference(new_encoded);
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
        assert!(new_child.slot < 8);
        assert_eq!(heap.get(new_child, 0).unwrap(), RecordValue::Int(999));

        drop((roots, heap, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
