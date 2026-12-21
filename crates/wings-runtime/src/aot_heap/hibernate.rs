use super::*;

pub(super) unsafe fn root_incoming(
    context: &mut ScalarContext,
    index: usize,
    encoded: u64,
) -> Result<(), u32> {
    let heap = unsafe { ops::heap_mut(context.heap_data.cast::<AotHeap>()) };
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

    #[inline]
    pub(crate) fn record_byte_undo(
        &mut self,
        reference: HeapRef,
        offset: usize,
        width: u8,
        saved: [u8; 8],
    ) {
        let cold = self.ensure_cold();
        let undos = cold
            .byte_undos
            .get_or_insert_with(|| Box::new([ByteUndo::EMPTY; MAX_BYTE_UNDOS]));
        let idx = usize::from(cold.byte_undo_len);
        undos[idx] = ByteUndo {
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
            let undo = undos[remaining];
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
            let undo = undos[idx];
            let live = self
                .heap
                .import_reference(undo.encoded)
                .is_ok_and(|reference| self.heap.bytes(reference).is_ok());
            if live {
                undos[usize::from(kept)] = undo;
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
        cold.byte_undos.as_deref().is_some_and(|undos| {
            undos[..usize::from(cold.byte_undo_len)]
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
        self.heap.clear_hibernate_needed();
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
            // (e.g. a 7-field `$State` in an 8-slot floor): growing by 1 step
            // to 16 is the steady working size, not a transient burst.
            if self.heap.should_defer_small_hibernation() {
                self.heap.clear_hibernate_needed();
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
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert_eq!(heap.stats().allocated, 2);
        heap.clear_incoming();
        heap.set_incoming(15, second.encoded()).unwrap();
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
        let mut heap = AotHeap::new_with_records(
            &process,
            64,
            &[wings_abi::RecordSchema {
                name: "$State".into(),
                fields: vec![("items".into(), wings_abi::ValueType::ListRef)],
            }],
        )
        .unwrap();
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
        let mut heap = AotHeap::new_with_records(
            &process,
            64,
            &[wings_abi::RecordSchema {
                name: "$State".into(),
                fields: vec![
                    ("a".into(), wings_abi::ValueType::ListRef),
                    ("b".into(), wings_abi::ValueType::ListRef),
                    ("c".into(), wings_abi::ValueType::ListRef),
                ],
            }],
        )
        .unwrap();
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
}
