use super::*;

pub(super) fn root_incoming(
    ctx: &mut HeapContext<'_>,
    index: usize,
    encoded: u64,
) -> Result<(), u32> {
    let heap = ctx.heap_mut();
    let reference = heap
        .heap
        .import_reference(encoded)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    heap.heap.pin_shared(reference);
    heap.set_incoming(index, reference.encoded())
}

impl AotHeap {
    pub(super) fn set_incoming(&mut self, index: usize, encoded: u64) -> Result<(), u32> {
        let bit = 1u64 << index;
        if let Some(slots) = self.cold.as_deref_mut().and_then(|c| c.incoming.as_mut()) {
            slots[index] = encoded;
        } else if self.incoming_mask & !bit == 0 {
            self.single_incoming = encoded;
        } else {
            let first = self.incoming_mask.trailing_zeros() as usize;
            let saved = self.single_incoming;
            let slots = self.ensure_incoming()?;
            slots[first] = saved;
            slots[index] = encoded;
        }
        self.incoming_mask |= bit;
        Ok(())
    }

    pub(crate) fn try_prepare_byte_undo(&mut self) -> bool {
        if self.cold.as_deref().is_some_and(|c| c.byte_undos.is_some()) {
            return true;
        }
        if self.try_ensure_cold().is_err() {
            return false;
        }
        let Ok(charge) = self
            .heap
            .account
            .reserve_bytes(std::mem::size_of::<[ByteUndo; MAX_BYTE_UNDOS]>() as u64)
        else {
            self.prune_cold_if_empty();
            return false;
        };
        let Ok(entries) = crate::heap::try_box([ByteUndo::EMPTY; MAX_BYTE_UNDOS]) else {
            drop(charge);
            self.prune_cold_if_empty();
            return false;
        };
        self.cold
            .as_deref_mut()
            .expect("cold initialized")
            .byte_undos = Some(ByteUndoBuf {
            entries,
            _charge: charge,
        });
        true
    }

    #[inline]
    pub(crate) fn record_byte_undo(
        &mut self,
        reference: HeapRef,
        offset: usize,
        width: u8,
        saved: [u8; 8],
    ) {
        if !self.try_prepare_byte_undo() {
            return;
        }
        let cold = self.cold.as_deref_mut().expect("cold prepared");
        let undos = cold.byte_undos.as_mut().expect("byte_undos prepared");
        let idx = usize::from(cold.byte_undo_len);
        undos.entries[idx] = ByteUndo {
            encoded: reference.encoded(),
            offset: offset as u32,
            width,
            saved,
        };
        cold.byte_undo_len += 1;
    }

    #[inline]
    pub(crate) fn commit_byte_undos(&mut self) {
        if let Some(cold) = self.cold.as_deref_mut() {
            cold.byte_undo_len = 0;
        }
    }

    pub(crate) fn rollback_byte_undos(&mut self) {
        let len = self.byte_undo_len();
        if len == 0 {
            return;
        }
        let Some(undos) = self.cold.as_deref_mut().and_then(|c| c.byte_undos.take()) else {
            if let Some(cold) = self.cold.as_deref_mut() {
                cold.byte_undo_len = 0;
            }
            return;
        };
        let mut remaining = len;
        while remaining > 0 {
            remaining -= 1;
            let undo = undos.entries[remaining];
            if let Ok(reference) = self.heap.import_reference(undo.encoded) {
                self.heap.restore_bytes_in_place(
                    reference,
                    undo.offset as usize,
                    usize::from(undo.width),
                    &undo.saved,
                );
            }
        }
        if let Some(cold) = self.cold.as_deref_mut() {
            cold.byte_undo_len = 0;
            cold.byte_undos = Some(undos);
        }
    }

    #[inline]
    pub(super) fn valid_cached_empty_list(&self) -> Option<HeapRef> {
        self.cached_empty_list_ref().filter(|&reference| {
            self.heap
                .has_layout(reference, self.heap.layout_for_index(0))
                .unwrap_or(false)
        })
    }

    pub(super) fn refresh_cached_handles(&mut self) {
        let valid = self.valid_cached_empty_list();
        self.set_cached_empty_list_ref(valid);
        if let Some(cold) = self.cold.as_deref_mut() {
            cold.lookup = None;
            cold.map_iter = None;
            cold.query = None;
        }
        let len = self.byte_undo_len();
        if len == 0 {
            return;
        }
        let Some(mut undos) = self.cold.as_deref_mut().and_then(|c| c.byte_undos.take()) else {
            if let Some(cold) = self.cold.as_deref_mut() {
                cold.byte_undo_len = 0;
            }
            return;
        };
        let mut kept = 0u8;
        for idx in 0..len {
            let undo = undos.entries[idx];
            let live = self
                .heap
                .import_reference(undo.encoded)
                .is_ok_and(|reference| self.heap.is_bytes(reference));
            if live {
                undos.entries[usize::from(kept)] = undo;
                kept += 1;
            }
        }
        if let Some(cold) = self.cold.as_deref_mut() {
            cold.byte_undo_len = kept;
            cold.byte_undos = Some(undos);
        }
    }

    #[inline]
    pub(crate) fn has_byte_undos_for(&self, reference: HeapRef) -> bool {
        let Some(cold) = self.cold.as_deref() else {
            return false;
        };
        if cold.byte_undo_len == 0 {
            return false;
        }
        let target = reference.encoded();
        cold.byte_undos.as_ref().is_some_and(|undos| {
            undos.entries[..usize::from(cold.byte_undo_len)]
                .iter()
                .any(|undo| undo.encoded == target)
        })
    }

    pub(crate) fn release_idle_caches(&mut self) -> bool {
        let mut reclaimed = false;
        if let Some(cold) = self.cold.as_deref_mut() {
            if self.incoming_mask == 0 && cold.incoming.take().is_some() {
                self.heap
                    .account
                    .refund_bytes(std::mem::size_of::<[u64; 64]>() as u64);
                reclaimed = true;
            }
            if cold.byte_undo_len == 0 && cold.byte_undos.take().is_some() {
                reclaimed = true;
            }
            reclaimed |= cold.map_iter.take().is_some();
            reclaimed |= cold.lookup.take().is_some();
            reclaimed |= cold.query.take().is_some();
        }
        self.prune_cold_if_empty();
        if self.heap.has_spare_buffers() || self.heap.has_spare_overflow() {
            self.heap.drop_spare_buffer();
            reclaimed = true;
        }
        if self.heap.has_worklist() {
            self.heap.drop_worklist();
            reclaimed = true;
        }
        if self.roots.shrink_to_min() {
            reclaimed = true;
        }
        reclaimed
    }

    pub(crate) fn hibernate(&mut self) -> Result<bool, String> {
        if self.incoming_mask != 0 || !self.roots.is_empty() {
            return Ok(false);
        }
        let mut reclaimed = false;
        let mut committed = self.committed_ref();
        let live_floor = usize::from(committed.is_some());
        if self.heap.stats().allocated > live_floor || self.heap.is_expanded() {
            self.roots.try_replace(&[committed])?;
            let collect_result = self.heap.collect(&self.roots);
            self.roots.replace(&[]);
            let stats = collect_result?;
            if self.heap.compact_for_shrink(&mut committed) {
                self.set_committed_ref(committed);
                self.cached_empty_list = 0;
                reclaimed = true;
            }
            self.refresh_cached_handles();
            if stats.reclaimed > 0 {
                reclaimed = true;
            }
            reclaimed |= self.heap.shrink_idle()?;
            self.heap.drop_worklist();
        }
        if self.release_idle_caches_full() {
            reclaimed = true;
        }
        self.heap.clear_hibernate_needed();
        Ok(reclaimed)
    }

    fn release_idle_caches_full(&mut self) -> bool {
        let mut reclaimed = self.release_idle_caches();
        if self.heap.drop_spare_buffer_full() {
            reclaimed = true;
        }
        reclaimed
    }

    #[inline]
    pub(crate) fn committed_encoded(&self) -> Option<i64> {
        (self.committed != 0).then_some(self.committed as i64)
    }

    #[inline]
    pub(crate) fn needs_idle_hibernate(&self) -> bool {
        self.heap.needs_hibernation()
            || self.cold.is_some()
            || self.heap.has_spare_buffers()
            || self.heap.has_spare_overflow()
            || self.heap.has_worklist()
            || self.roots.is_expanded()
    }

    #[inline]
    pub(crate) fn hibernate_if_expanded(&mut self) -> bool {
        if self.incoming_mask != 0 || !self.roots.is_empty() {
            return false;
        }
        if let Some(committed) = self.committed_ref() {
            self.heap.sweep_except_sole_leaf(committed);
            self.refresh_cached_handles();
        }
        if self.heap.needs_hibernation() {
            // Avoid grow(8->16) / hibernate(16->8) thrashing on active actors
            // whose live state already fills >= 75% of the minimum slot floor
            // (e.g. a 7-field `$State` in an 8-slot floor): keep `hibernate_needed`
            // armed so idle cooling / explicit `trim_idle` can still run a full
            // GC + compact + shrink + park once the actor cools down.
            if self.heap.should_defer_small_hibernation() {
                self.release_idle_caches()
            } else {
                self.hibernate().unwrap_or(false)
            }
        } else if self.cold.as_deref().is_some_and(|c| {
            c.incoming.is_some()
                || (c.byte_undo_len == 0 && c.byte_undos.is_some())
                || c.map_iter.is_some()
                || c.lookup.is_some()
                || c.query.is_some()
        }) || self.heap.has_spare_buffers()
            || self.heap.has_spare_overflow()
            || self.heap.has_worklist()
            || self.roots.is_expanded()
        {
            self.release_idle_caches()
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_incoming_root_survives_failed_promotion_and_sparse_indices() {
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new_with_records(&account, 8, &[]).unwrap();
        let layout = heap.heap.layout_for_index(0);
        let first = heap.heap.allocate(layout, &[RecordValue::Unit]).unwrap();
        let second = heap.heap.allocate(layout, &[RecordValue::Unit]).unwrap();
        let baseline = runtime.used();
        let hold = account
            .reserve_bytes(limits.bytes - baseline.bytes)
            .unwrap();
        heap.set_incoming(63, second.encoded()).unwrap();
        heap.set_incoming(63, first.encoded()).unwrap();
        assert!(heap.cold.is_none());
        assert_eq!(
            heap.set_incoming(1, second.encoded()),
            Err(STATUS_HEAP_EXHAUSTED)
        );
        assert_eq!(heap.incoming_mask, 1 << 63);
        drop(hold);
        heap.set_incoming(1, second.encoded()).unwrap();
        // SAFETY: Null shadow frame is explicitly accepted by `AotHeap::collect`.
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert_eq!(heap.stats().allocated, 2);
        heap.clear_incoming();
        heap.set_incoming(15, second.encoded()).unwrap();
        // SAFETY: Null shadow frame is explicitly accepted by `AotHeap::collect`.
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert_eq!(heap.stats().allocated, 1);
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn expanded_heap_retriggers_hibernation_after_later_state_clear() {
        let limits = Resources {
            bytes: 4 << 20,
            processes: 4,
            messages: 32,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let shared = SharedAotLayouts::build(wings_abi::SchemaSet::new(
            &[wings_abi::RecordSchema {
                name: "$State".into(),
                fields: vec![("items".into(), wings_abi::ValueType::ListRef(0))],
            }],
            &[wings_abi::ValueType::Int],
            &[],
        ))
        .unwrap();
        let mut heap = AotHeap::new_with_shared_layouts(&process, 64, &shared).unwrap();
        let base_cap = heap.stats().capacity;
        let layout = heap.named_layout(0).unwrap();
        let empty = heap
            .heap
            .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
            .unwrap();
        let mut list = empty;
        for i in 0..20i64 {
            list = heap
                .heap
                .allocate(
                    heap.heap.layout_for_index(1),
                    &[RecordValue::Int(i), RecordValue::Ref(list)],
                )
                .unwrap();
        }
        let full_state = heap
            .heap
            .allocate(layout, &[RecordValue::Ref(list)])
            .unwrap();
        heap.commit_typed(
            wings_abi::ValueType::RecordRef(0),
            full_state.encoded() as i64,
        )
        .unwrap();
        assert!(heap.stats().capacity >= 32);

        // First idle while state is still large: cannot shrink, clears hibernate_needed.
        heap.hibernate_if_expanded();
        let expanded_cap = heap.stats().capacity;
        assert!(expanded_cap >= 32);
        assert!(!heap.heap.needs_hibernation());

        // Later handler clears state back to empty list: commit must re-arm hibernation.
        let cleared_state = heap
            .heap
            .allocate(layout, &[RecordValue::Ref(empty)])
            .unwrap();
        heap.commit_typed(
            wings_abi::ValueType::RecordRef(0),
            cleared_state.encoded() as i64,
        )
        .unwrap();
        assert!(heap.heap.needs_hibernation());

        assert!(heap.hibernate_if_expanded());
        assert!(heap.stats().capacity < expanded_cap);
        assert_eq!(heap.stats().capacity, base_cap.max(2));
        assert_eq!(heap.stats().allocated, 2);

        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn idle_hibernation_shrinks_non_power_of_two_live_floor_tightly() {
        let limits = Resources {
            bytes: 4 << 20,
            processes: 4,
            messages: 32,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let shared = SharedAotLayouts::build(wings_abi::SchemaSet::new(
            &[wings_abi::RecordSchema {
                name: "$State".into(),
                fields: vec![
                    ("a".into(), wings_abi::ValueType::ListRef(0)),
                    ("b".into(), wings_abi::ValueType::ListRef(0)),
                    ("c".into(), wings_abi::ValueType::ListRef(0)),
                ],
            }],
            &[wings_abi::ValueType::Int],
            &[],
        ))
        .unwrap();
        let mut heap = AotHeap::new_with_shared_layouts(&process, 64, &shared).unwrap();
        let layout = heap.named_layout(0).unwrap();
        let empty = heap
            .heap
            .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
            .unwrap();
        let mut list = empty;
        for i in 0..24i64 {
            list = heap
                .heap
                .allocate(
                    heap.heap.layout_for_index(1),
                    &[RecordValue::Int(i), RecordValue::Ref(list)],
                )
                .unwrap();
        }
        let burst = heap
            .heap
            .allocate(
                layout,
                &[
                    RecordValue::Ref(list),
                    RecordValue::Ref(empty),
                    RecordValue::Ref(empty),
                ],
            )
            .unwrap();
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), burst.encoded() as i64)
            .unwrap();
        assert!(heap.stats().capacity >= 32);

        // Clear down to 3 distinct live slots (state + 2 single-node lists).
        let n1 = heap
            .heap
            .allocate(
                heap.heap.layout_for_index(1),
                &[RecordValue::Int(1), RecordValue::Ref(empty)],
            )
            .unwrap();
        let cleared = heap
            .heap
            .allocate(
                layout,
                &[
                    RecordValue::Ref(n1),
                    RecordValue::Ref(empty),
                    RecordValue::Ref(empty),
                ],
            )
            .unwrap();
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), cleared.encoded() as i64)
            .unwrap();
        assert!(heap.hibernate_if_expanded());
        assert_eq!(heap.stats().allocated, 3);
        assert_eq!(heap.stats().capacity, 3);

        // Next growth from non-power-of-two capacity restores power-of-two sizing.
        for i in 0..4i64 {
            let _ = heap
                .heap
                .allocate(
                    heap.heap.layout_for_index(1),
                    &[RecordValue::Int(i), RecordValue::Ref(empty)],
                )
                .unwrap();
        }
        assert!(heap.stats().capacity.is_power_of_two());

        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn small_expanded_heap_keeps_hibernate_armed_for_idle_reclaim_and_park() {
        let limits = Resources {
            bytes: 4 << 20,
            processes: 4,
            messages: 32,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let shared = SharedAotLayouts::build(wings_abi::SchemaSet::new(
            &[wings_abi::RecordSchema {
                name: "$State".into(),
                fields: vec![
                    ("title".into(), wings_abi::ValueType::StringRef),
                    ("recent".into(), wings_abi::ValueType::ListRef(0)),
                ],
            }],
            &[wings_abi::ValueType::Int],
            &[],
        ))
        .unwrap();
        let alloc_str = |h: &mut RecordHeap, text: &[u8]| -> HeapRef {
            let mut buf = h.prepare_bytes(text.len()).unwrap();
            buf.as_mut_vec().extend_from_slice(text);
            let mut pending = Some(buf);
            let mut cursor = 0;
            loop {
                if let Some(r) = h
                    .allocate_string_chunk(&mut pending, text.len(), &mut cursor)
                    .unwrap()
                {
                    return r;
                }
            }
        };
        let mut heap = AotHeap::new_with_shared_layouts(&process, 256, &shared).unwrap();
        let layout = heap.named_layout(0).unwrap();
        let empty = heap
            .heap
            .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
            .unwrap();
        let label = alloc_str(&mut heap.heap, b"room-item-payload");
        let mut list = empty;
        for i in 0..7i64 {
            list = heap
                .heap
                .allocate(
                    heap.heap.layout_for_index(1),
                    &[RecordValue::Int(i), RecordValue::Ref(list)],
                )
                .unwrap();
        }
        let burst = heap
            .heap
            .allocate(layout, &[RecordValue::Ref(label), RecordValue::Ref(list)])
            .unwrap();
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), burst.encoded() as i64)
            .unwrap();
        assert_eq!(heap.stats().capacity, 16);

        // Simulate an in-handler clear + explicit gc() before commit: old and new
        // states are both live during the collection and get promoted to old gen.
        let cleared_title = alloc_str(&mut heap.heap, b"");
        let cleared = heap
            .heap
            .allocate(
                layout,
                &[RecordValue::Ref(cleared_title), RecordValue::Ref(empty)],
            )
            .unwrap();
        heap.roots
            .try_replace(&[Some(burst), Some(cleared)])
            .unwrap();
        heap.heap.collect(&heap.roots).unwrap();
        heap.roots.replace(&[]);

        // Commit the cleared state (living at high slots) while old burst objects
        // are still uncollected in the 16-slot table.
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), cleared.encoded() as i64)
            .unwrap();
        assert_eq!(heap.stats().capacity, 16);
        assert!(heap.heap.should_defer_small_hibernation());

        // Hot-path hibernation defers 16->shrink to avoid thrashing, but keeps
        // `needs_idle_hibernate()` armed for idle/trim reclamation.
        let _ = heap.hibernate_if_expanded();
        assert_eq!(heap.stats().capacity, 16);
        assert!(heap.needs_idle_hibernate());
        assert!(heap.park().is_none());

        // Idle/explicit hibernation collects dead old state, compacts high slots,
        // shrinks the table, and enables parking into a compact `DormantHeap`.
        assert!(heap.hibernate().unwrap());
        assert!(
            !heap.needs_idle_hibernate(),
            "needs_hib={}, cold={}, spare_buf={}, spare_ov={}, wl={}, roots_exp={}",
            heap.heap.needs_hibernation(),
            heap.cold.is_some(),
            heap.heap.has_spare_buffers(),
            heap.heap.has_spare_overflow(),
            heap.heap.has_worklist(),
            heap.roots.is_expanded()
        );
        assert!(heap.stats().capacity <= 8);
        assert_eq!(heap.stats().allocated, 3);
        let parked_committed = heap.committed_encoded().unwrap();
        let mut dormant = heap.park().expect("cleared heap should park");
        drop(heap);

        // Verify resumed heap preserves committed reference and empty state.
        let resumed = AotHeap::resume(&mut dormant, &process, &shared).unwrap();
        assert_eq!(resumed.committed_encoded(), Some(parked_committed));
        let root_ref = resumed.committed_ref().unwrap();
        let RecordValue::Ref(title_ref) = resumed.heap.get(root_ref, 0).unwrap() else {
            panic!("expected string ref");
        };
        assert_eq!(resumed.heap.string_bytes(title_ref).unwrap(), b"");

        drop(resumed);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn cold_storage_and_byte_undo_buffers_reserve_rollback_and_refund_on_hibernate_and_drop() {
        let limits = Resources {
            bytes: 32 * 1024,
            processes: 4,
            messages: 16,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&process, 16).unwrap();
        let base_bytes = runtime.used().bytes;
        assert!(heap.cold.is_none());

        // 1. Exhaust byte quota so `AotHeapCold` cannot be allocated.
        let headroom = limits.bytes - runtime.used().bytes;
        let pin = process.reserve_bytes(headroom).unwrap();
        assert_eq!(heap.ensure_incoming(), Err(STATUS_HEAP_EXHAUSTED));
        assert!(heap.cold.is_none());
        assert!(!heap.try_prepare_byte_undo());
        assert!(heap.cold.is_none());
        assert_eq!(runtime.used().bytes, limits.bytes);
        drop(pin);
        assert_eq!(runtime.used().bytes, base_bytes);

        // 2. Allow `AotHeapCold` but leave insufficient room for `[u64; 64]` incoming table:
        //    `ensure_incoming` must roll back `AotHeapCold` and restore exact baseline.
        let cold_size = std::mem::size_of::<AotHeapCold>() as u64;
        let incoming_size = std::mem::size_of::<[u64; 64]>() as u64;
        let undo_size = std::mem::size_of::<[ByteUndo; MAX_BYTE_UNDOS]>() as u64;
        let pin = process.reserve_bytes(headroom - cold_size - 8).unwrap();
        assert_eq!(heap.ensure_incoming(), Err(STATUS_HEAP_EXHAUSTED));
        assert!(heap.cold.is_none());
        drop(pin);
        assert_eq!(runtime.used().bytes, base_bytes);

        // 3. Normal activation charges `AotHeapCold`, `[u64; 64]`, and `byte_undos` once each.
        let _ = heap.ensure_incoming().unwrap();
        assert_eq!(runtime.used().bytes, base_bytes + cold_size + incoming_size);
        assert!(heap.try_prepare_byte_undo());
        assert_eq!(
            runtime.used().bytes,
            base_bytes + cold_size + incoming_size + undo_size
        );

        // 4. Idle hibernation releases caches and refunds all cold charges back to baseline.
        assert!(heap.release_idle_caches());
        assert!(heap.cold.is_none());
        assert_eq!(runtime.used().bytes, base_bytes);

        // 5. Dropping a heap with active cold storage refunds every level to zero.
        let _ = heap.ensure_incoming().unwrap();
        assert!(heap.try_prepare_byte_undo());
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn large_heap_hibernate_remap_park_and_resume_preserve_capacity_and_quotas() {
        use crate::heap::map::{
            FNV_OFFSET, MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry, fnv1a_finish, fnv1a_update,
        };
        use crate::heap::{MAX_RECORDS, PreparedMap, StoredMap};

        let limits = Resources {
            bytes: 32 << 20,
            processes: 4,
            messages: 32,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let shared = SharedAotLayouts::build(wings_abi::SchemaSet::new(
            &[
                wings_abi::RecordSchema {
                    name: "$State".into(),
                    fields: vec![
                        ("label".into(), wings_abi::ValueType::StringRef),
                        ("items".into(), wings_abi::ValueType::ListRef(0)),
                        ("snap_a".into(), wings_abi::ValueType::MapRef(0)),
                        ("snap_b".into(), wings_abi::ValueType::MapRef(0)),
                    ],
                },
                wings_abi::RecordSchema {
                    name: "Entry".into(),
                    fields: vec![("v".into(), wings_abi::ValueType::Int)],
                },
            ],
            &[wings_abi::ValueType::Int],
            &[wings_abi::MapSchema {
                key: wings_abi::ValueType::StringRef,
                value: wings_abi::ValueType::RecordRef(1),
            }],
        ))
        .unwrap();

        let alloc_str = |h: &mut RecordHeap, text: &str| -> HeapRef {
            let mut buf = h.prepare_bytes(text.len()).unwrap();
            buf.as_mut_vec().extend_from_slice(text.as_bytes());
            let mut pending = Some(buf);
            let mut cursor = 0;
            loop {
                if let Some(r) = h
                    .allocate_string_chunk(&mut pending, text.chars().count(), &mut cursor)
                    .unwrap()
                {
                    return r;
                }
            }
        };
        let insert_map = |h: &mut RecordHeap,
                          current: Option<HeapRef>,
                          k_ref: HeapRef,
                          k_text: &str,
                          v_ref: HeapRef|
         -> HeapRef {
            let hash = fnv1a_finish(fnv1a_update(FNV_OFFSET, k_text.as_bytes()));
            let prepared = {
                let empty = StoredMap::empty(MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF);
                let base = current.map(|r| h.map(r).unwrap()).unwrap_or(&empty);
                let mut eq = |a: u64, b: u64| -> Result<bool, u32> {
                    let ar = h.import_reference(a).map_err(|_| 1u32)?;
                    let br = h.import_reference(b).map_err(|_| 1u32)?;
                    Ok(h.string_view(ar).map_err(|_| 1u32)?.0
                        == h.string_view(br).map_err(|_| 1u32)?.0)
                };
                PreparedMap::from_insert(
                    base,
                    MapEntry {
                        hash,
                        key: k_ref.encoded(),
                        value: v_ref.encoded(),
                    },
                    &process,
                    &mut eq,
                )
                .unwrap()
            };
            let mut pending = Some(prepared);
            let mut cursor = 0;
            loop {
                if let Some(r) = h.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
                    return r;
                }
            }
        };
        let lookup_map = |h: &RecordHeap, m_ref: HeapRef, k_text: &str| -> Option<i64> {
            let hash = fnv1a_finish(fnv1a_update(FNV_OFFSET, k_text.as_bytes()));
            let mut eq = |existing: u64, _probe: u64| -> Result<bool, u32> {
                let er = h.import_reference(existing).map_err(|_| 1u32)?;
                Ok(h.string_view(er).map_err(|_| 1u32)?.0 == k_text.as_bytes())
            };
            let enc = h.map(m_ref).unwrap().lookup(hash, 0, &mut eq).unwrap()?;
            let v_ref = h.import_reference(enc).unwrap();
            let RecordValue::Int(n) = h.get(v_ref, 0).unwrap() else {
                panic!("expected Entry.v int");
            };
            Some(n)
        };

        let mut heap = AotHeap::new_with_shared_layouts(&process, MAX_RECORDS, &shared).unwrap();
        assert_eq!(heap.stats().capacity, 2);
        let state_layout = heap.named_layout(0).unwrap();
        let entry_layout = heap.named_layout(1).unwrap();
        let empty_list = heap
            .heap
            .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
            .unwrap();

        // Force growth to 4,096 slots with unreachable low-slot records so live state sits >= 2,200.
        for i in 0..2_200i64 {
            let _ = heap
                .heap
                .allocate(entry_layout, &[RecordValue::Int(i)])
                .unwrap();
        }
        assert_eq!(heap.stats().capacity, 4_096);

        let label = alloc_str(&mut heap.heap, "hibernated-large-state");
        let mut list = empty_list;
        for i in 0..5i64 {
            list = heap
                .heap
                .allocate(
                    heap.heap.layout_for_index(1),
                    &[RecordValue::Int(i + 10), RecordValue::Ref(list)],
                )
                .unwrap();
        }
        let mut snap_a = None;
        for i in 0..6i64 {
            let kt = format!("k-{i}");
            let k = alloc_str(&mut heap.heap, &kt);
            let v = heap
                .heap
                .allocate(entry_layout, &[RecordValue::Int(i * 100 + 7)])
                .unwrap();
            snap_a = Some(insert_map(&mut heap.heap, snap_a, k, &kt, v));
        }
        let snap_a = snap_a.unwrap();
        let kt_extra = "k-extra";
        let k_extra = alloc_str(&mut heap.heap, kt_extra);
        let v_extra = heap
            .heap
            .allocate(entry_layout, &[RecordValue::Int(999)])
            .unwrap();
        let snap_b = insert_map(&mut heap.heap, Some(snap_a), k_extra, kt_extra, v_extra);
        let committed = heap
            .heap
            .allocate(
                state_layout,
                &[
                    RecordValue::Ref(label),
                    RecordValue::Ref(list),
                    RecordValue::Ref(snap_a),
                    RecordValue::Ref(snap_b),
                ],
            )
            .unwrap();
        heap.commit_typed(
            wings_abi::ValueType::RecordRef(0),
            committed.encoded() as i64,
        )
        .unwrap();

        let bytes_before_hibernate = process.used().bytes;
        assert!(heap.hibernate().unwrap());
        let bytes_after_hibernate = process.used().bytes;
        assert!(
            heap.stats().capacity < 64,
            "expected large heap to shrink below 64 slots, got {}",
            heap.stats().capacity
        );
        assert!(
            bytes_after_hibernate + 100_000 < bytes_before_hibernate,
            "expected significant quota refund on hibernate ({bytes_before_hibernate} -> {bytes_after_hibernate})"
        );

        // Verify relocated committed state (string, list, and both shared maps).
        let state_ref = heap.committed_ref().unwrap();
        let RecordValue::Ref(lbl_ref) = heap.heap.get(state_ref, 0).unwrap() else {
            panic!("expected label ref");
        };
        assert_eq!(
            heap.heap.string_view(lbl_ref).unwrap().0,
            b"hibernated-large-state"
        );
        let RecordValue::Ref(a_ref) = heap.heap.get(state_ref, 2).unwrap() else {
            panic!("expected snap_a ref");
        };
        let RecordValue::Ref(b_ref) = heap.heap.get(state_ref, 3).unwrap() else {
            panic!("expected snap_b ref");
        };
        for i in 0..6i64 {
            let kt = format!("k-{i}");
            assert_eq!(lookup_map(&heap.heap, a_ref, &kt), Some(i * 100 + 7));
            assert_eq!(lookup_map(&heap.heap, b_ref, &kt), Some(i * 100 + 7));
        }
        assert_eq!(lookup_map(&heap.heap, a_ref, kt_extra), None);
        assert_eq!(lookup_map(&heap.heap, b_ref, kt_extra), Some(999));

        // Clear to a compact parkable state, hibernate, park into DormantHeap, and resume.
        let empty_str = alloc_str(&mut heap.heap, "");
        let empty_map = {
            let mut pending = Some(PreparedMap::empty(MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF));
            let mut cursor = 0;
            loop {
                if let Some(r) = heap
                    .heap
                    .allocate_map_chunk(&mut pending, &mut cursor)
                    .unwrap()
                {
                    break r;
                }
            }
        };
        let cleared = heap
            .heap
            .allocate(
                state_layout,
                &[
                    RecordValue::Ref(empty_str),
                    RecordValue::Ref(empty_list),
                    RecordValue::Ref(empty_map),
                    RecordValue::Ref(empty_map),
                ],
            )
            .unwrap();
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), cleared.encoded() as i64)
            .unwrap();
        assert!(heap.hibernate().unwrap());
        let parked_committed = heap.committed_encoded().unwrap();
        let bytes_before_park = process.used().bytes;
        let mut dormant = heap.park().expect("cleared large-max heap should park");
        drop(heap);
        // Parking keeps the exact prepaid quota consistent across park -> resume.
        assert_eq!(process.used().bytes, bytes_before_park);

        let mut resumed = AotHeap::resume(&mut dormant, &process, &shared).unwrap();
        assert_eq!(resumed.committed_encoded(), Some(parked_committed));
        assert_eq!(process.used().bytes, bytes_before_park);

        // Resumed heap retained its 65,536 max_capacity and can grow past 1,024 slots again.
        let mut chain = resumed.committed_ref().unwrap();
        for i in 0..1_500i64 {
            chain = resumed
                .heap
                .allocate(
                    resumed.heap.layout_for_index(1),
                    &[RecordValue::Int(i), RecordValue::Ref(chain)],
                )
                .unwrap();
        }
        assert_eq!(resumed.stats().capacity, 2_048);
        assert!(resumed.stats().allocated > 1_500);

        drop((resumed, dormant, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
