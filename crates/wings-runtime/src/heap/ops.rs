use super::*;

impl RecordHeap {
    pub(super) const ACTIVE_SHRINK_BASE_DEFERRALS: u8 = 2;
    const ACTIVE_SHRINK_MAX_DEFERRALS: u8 = 64;
    const SHRINK_PENDING_GROW: u8 = 1;
    const SHRINK_PRESSURE: u8 = 2;

    pub fn grow(&mut self) -> Result<usize, String> {
        let old_cap = self.slots.len();
        if old_cap >= usize::from(self.max_capacity) {
            return Err(crate::RuntimeError::HeapCapacityExhausted.into());
        }
        let next_pow2 = old_cap
            .checked_next_power_of_two()
            .filter(|&p| p > old_cap)
            .unwrap_or_else(|| old_cap.saturating_mul(2));
        let new_cap = next_pow2
            .max(old_cap.saturating_add(1))
            .min(usize::from(self.max_capacity));
        let old_bytes = Self::table_bytes(old_cap, self.schemas.owned_len());
        let new_bytes = Self::table_bytes(new_cap, self.schemas.owned_len());
        let delta_bytes = new_bytes.saturating_sub(old_bytes) as u64;
        let delta_charge = match self.account.reserve(Resources {
            bytes: delta_bytes,
            ..Resources::default()
        }) {
            Ok(charge) => charge,
            Err(err) => {
                // Remember quota pressure so the allocation retry's collection
                // can reclaim table bytes immediately instead of deferring.
                self.shrink_flags |= Self::SHRINK_PRESSURE;
                return Err(err);
            }
        };

        let mut new_slots = Vec::new();
        new_slots
            .try_reserve_exact(new_cap)
            .map_err(|error| error.to_string())?;
        let mut new_free_bits = FreeBits::new_all_free(new_cap)?;
        {
            let dst = new_free_bits.as_mut_slice(new_cap);
            let src = self.free_bits.as_slice(old_cap);
            dst[..src.len()].copy_from_slice(src);
            // Set newly added bits in the partial old tail word (if any).
            let old_tail = old_cap & 63;
            if old_tail != 0 {
                let tail_word = old_cap >> 6;
                let new_bits_in_word = if (new_cap >> 6) == tail_word {
                    ((1u64 << (new_cap & 63)) - 1) & !((1u64 << old_tail) - 1)
                } else {
                    !((1u64 << old_tail) - 1)
                };
                dst[tail_word] |= new_bits_in_word;
            }
        }
        // Prepare every fallible side table before touching the live heap.
        // A failed growth therefore leaves slots, bitmaps, and charging intact.
        let new_old_bits = match self.nursery.prepare_grow(old_cap, new_cap) {
            Ok(bits) => bits,
            Err(err) => {
                new_free_bits.release(new_cap);
                return Err(err);
            }
        };

        self.drop_worklist();
        let old_slots = std::mem::take(&mut self.slots);
        new_slots.extend(old_slots.into_vec());
        new_slots.resize_with(new_cap, Slot::empty);

        self.slots = new_slots.into_boxed_slice();
        self.free_bits.release(old_cap);
        self.free_bits = new_free_bits;
        self.nursery.replace_bits(old_cap, new_old_bits);
        self.table_charged_bytes +=
            u32::try_from(delta_charge.into_raw_bytes()).expect("record heap table delta fits");
        self.free_hint = self.free_hint.min(old_cap as u16);
        self.hibernate_needed = true;
        if self.shrink_flags & Self::SHRINK_PENDING_GROW != 0 {
            self.shrink_backoff = self
                .shrink_backoff
                .saturating_mul(2)
                .min(Self::ACTIVE_SHRINK_MAX_DEFERRALS);
            self.shrink_flags &= !Self::SHRINK_PENDING_GROW;
        }
        self.shrink_flags &= !Self::SHRINK_PRESSURE;
        self.shrink_deferrals = self.shrink_backoff;
        Ok(new_cap)
    }

    pub fn try_shrink(&mut self) -> Result<bool, String> {
        self.shrink_unused_tail(false)
    }

    pub(crate) fn shrink_idle(&mut self) -> Result<bool, String> {
        self.shrink_unused_tail(true)
    }

    /// Active-phase shrink policy: defer after growth, back off when a shrink
    /// is followed by a grow, and let quota pressure or idle hibernation bypass
    /// the lag so memory can still be reclaimed promptly.
    pub(crate) fn shrink_after_active_gc(&mut self) -> Result<bool, String> {
        let pressure = self.shrink_flags & Self::SHRINK_PRESSURE != 0;
        if self.should_defer_small_hibernation() && !pressure {
            return Ok(false);
        }
        if pressure {
            let shrunk = self.shrink_unused_tail(false)?;
            if shrunk {
                self.shrink_flags &= !(Self::SHRINK_PRESSURE | Self::SHRINK_PENDING_GROW);
                self.shrink_deferrals = self.shrink_backoff;
            }
            return Ok(shrunk);
        }
        if usize::from(self.allocated) > self.slots.len() / 2 {
            return Ok(false);
        }
        if self.shrink_deferrals > 0 {
            self.shrink_deferrals -= 1;
            return Ok(false);
        }
        let shrunk = self.shrink_unused_tail(false)?;
        if shrunk {
            if self.shrink_flags & Self::SHRINK_PENDING_GROW != 0 {
                self.shrink_backoff =
                    (self.shrink_backoff / 2).max(Self::ACTIVE_SHRINK_BASE_DEFERRALS);
            }
            self.shrink_flags |= Self::SHRINK_PENDING_GROW;
            self.shrink_deferrals = self.shrink_backoff;
        }
        Ok(shrunk)
    }

    pub(super) fn shrink_unused_tail(&mut self, idle: bool) -> Result<bool, String> {
        let old_cap = self.slots.len();
        let min_cap = usize::from(self.min_capacity);
        let mut target_cap = old_cap;
        while target_cap > min_cap {
            let next = (target_cap / 2).max(min_cap);
            if self.slots[next..target_cap]
                .iter()
                .any(|slot| slot.occupied || slot.generation == 0 || !slot.extra.is_none())
            {
                break;
            }
            target_cap = next;
            if !idle {
                break;
            }
        }
        if idle {
            let min_live_end = self
                .slots
                .iter()
                .rposition(|slot| slot.occupied || slot.generation == 0 || !slot.extra.is_none())
                .map_or(0, |idx| idx + 1);
            let exact = min_live_end.max(min_cap);
            // Shrink below power-of-two halving only when it actually saves a
            // significant fraction (e.g., after draining/clearing state), avoiding
            // repeated shrink/grow thrash during steady accumulation.
            if exact < target_cap && exact * 2 <= old_cap {
                target_cap = exact;
            }
        }
        if target_cap == old_cap {
            return Ok(false);
        }

        let new_bytes = Self::table_bytes(target_cap, self.schemas.owned_len()) as u64;
        let mut new_slots = Vec::new();
        new_slots
            .try_reserve_exact(target_cap)
            .map_err(|error| error.to_string())?;
        let new_bitmap_words = target_cap.div_ceil(64);
        let mut new_free_bits = FreeBits::new_zeroed(target_cap)?;
        {
            let dst = new_free_bits.as_mut_slice(target_cap);
            dst.copy_from_slice(&self.free_bits.as_slice(old_cap)[..new_bitmap_words]);
            let tail_bits = target_cap & 63;
            if tail_bits != 0 {
                dst[new_bitmap_words - 1] &= (1u64 << tail_bits) - 1;
            }
        }
        let new_old_bits = match self.nursery.prepare_shrink(old_cap, target_cap) {
            Ok(bits) => bits,
            Err(err) => {
                new_free_bits.release(target_cap);
                return Err(err);
            }
        };

        self.drop_worklist();
        let old_slots = std::mem::take(&mut self.slots);
        new_slots.extend(old_slots.into_vec().into_iter().take(target_cap));

        self.slots = new_slots.into_boxed_slice();
        self.free_bits.release(old_cap);
        self.free_bits = new_free_bits;
        self.nursery.replace_bits(old_cap, new_old_bits);
        self.free_hint = self.free_hint.min(target_cap as u16);
        self.drop_spare_buffer();

        // Refund excess capacity atomically without releasing-and-reacquiring quota.
        let refund = u64::from(self.table_charged_bytes).saturating_sub(new_bytes);
        self.account.refund_bytes(refund);
        self.table_charged_bytes =
            u32::try_from(new_bytes).expect("record heap table bytes fits in u32");
        Ok(true)
    }

    pub fn register_layout(&mut self, fields: &[FieldType]) -> Result<RecordLayout, String> {
        if fields.len() > MAX_FIELDS {
            return Err(format!("record layout exceeds {MAX_FIELDS} fields"));
        }
        if let Some(index) = self.schemas.as_slice()[..usize::from(self.layout_count)]
            .iter()
            .position(|schema| schema.fields[..schema.count] == *fields)
        {
            return Ok(RecordLayout {
                heap: self.identity,
                index: index as u16,
            });
        }
        self.register_distinct_layout(fields)
    }

    pub(crate) fn register_distinct_layout(
        &mut self,
        fields: &[FieldType],
    ) -> Result<RecordLayout, String> {
        if fields.len() > MAX_FIELDS {
            return Err(format!("record layout exceeds {MAX_FIELDS} fields"));
        }
        let SchemaTable::Owned(schemas) = &mut self.schemas else {
            return Err("shared record schema table is read-only".into());
        };
        let index = usize::from(self.layout_count);
        if index == schemas.len() {
            return Err("record layout capacity exhausted".into());
        }
        schemas[index].fields[..fields.len()].copy_from_slice(fields);
        schemas[index].count = fields.len();
        self.layout_count += 1;
        Ok(RecordLayout {
            heap: self.identity,
            index: index as u16,
        })
    }

    pub fn allocate(
        &mut self,
        layout: RecordLayout,
        values: &[RecordValue],
    ) -> Result<HeapRef, String> {
        let mut cursor = 0;
        loop {
            if let Some(reference) = self.allocate_chunk(layout, values, &mut cursor)? {
                return Ok(reference);
            }
        }
    }

    #[inline]
    pub(super) fn mark_slot_occupied(&mut self, index: usize) {
        let cap = self.slots.len();
        self.free_bits.as_mut_slice(cap)[index >> 6] &= !(1u64 << (index & 63));
    }

    #[inline]
    pub(super) fn mark_slot_free(&mut self, index: usize) {
        let cap = self.slots.len();
        self.free_bits.as_mut_slice(cap)[index >> 6] |= 1u64 << (index & 63);
    }

    #[inline]
    pub(super) fn find_free_slot(&self, start: usize, end: usize) -> Option<usize> {
        let cap = self.slots.len();
        let bits = self.free_bits.as_slice(cap);
        if start == 0 {
            let hint = usize::from(self.free_hint);
            if hint < cap && (bits[hint >> 6] & (1u64 << (hint & 63))) != 0 {
                return Some(hint);
            }
            for (word_idx, &word) in bits.iter().enumerate() {
                if word != 0 {
                    return Some((word_idx << 6) + word.trailing_zeros() as usize);
                }
            }
            return None;
        }
        let mut idx = start;
        while idx < end {
            let word_idx = idx >> 6;
            let bit = idx & 63;
            let width = (end - idx).min(64 - bit);
            let mask = if width == 64 {
                u64::MAX
            } else {
                ((1u64 << width) - 1) << bit
            };
            let masked = bits[word_idx] & mask;
            if masked != 0 {
                return Some((word_idx << 6) + masked.trailing_zeros() as usize);
            }
            idx += width;
        }
        None
    }

    pub(crate) fn allocate_chunk(
        &mut self,
        layout: RecordLayout,
        values: &[RecordValue],
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        let schema = *self.schema(layout)?;
        if values.len() != schema.count {
            return Err("record field count mismatch".into());
        }
        let mut fields = [0; MAX_FIELDS];
        for (index, (ty, value)) in schema.fields[..schema.count].iter().zip(values).enumerate() {
            fields[index] = match (ty, value) {
                (FieldType::Int, RecordValue::Int(value)) => *value as u64,
                (FieldType::Bool, RecordValue::Bool(value)) => u64::from(*value),
                (FieldType::Unit, RecordValue::Unit) => 0,
                (FieldType::Ref, RecordValue::Ref(reference)) => {
                    self.validate(*reference)?;
                    (u64::from(reference.generation) << 32) | u64::from(reference.slot)
                }
                _ => return Err("record field type mismatch".into()),
            };
        }
        let end = (*cursor + WORK_CHUNK).min(self.slots.len());
        let index = match self.find_free_slot(*cursor, end) {
            Some(index) => index,
            None => {
                *cursor = end;
                if end == self.slots.len() {
                    if self.slots.len() < usize::from(self.max_capacity) {
                        self.grow()?;
                        self.find_free_slot(0, self.slots.len())
                            .ok_or(crate::RuntimeError::HeapCapacityExhausted)?
                    } else {
                        return Err(crate::RuntimeError::HeapCapacityExhausted.into());
                    }
                } else {
                    return Ok(None);
                }
            }
        };
        let overflow_fields = schema.count.saturating_sub(INLINE_RECORD_FIELDS);
        let overflow_index = if overflow_fields > 0 {
            Some(self.allocate_overflow_entry(overflow_fields)?)
        } else {
            None
        };
        for value in values {
            if let RecordValue::Ref(child) = value {
                self.slots[child.slot as usize].unique = 0;
            }
        }
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields
                .copy_from_slice(&fields[..INLINE_RECORD_FIELDS]);
            if let Some(overflow_idx) = overflow_index {
                let dst = self.overflow.get_mut(overflow_idx);
                dst[..overflow_fields].copy_from_slice(
                    &fields[INLINE_RECORD_FIELDS..INLINE_RECORD_FIELDS + overflow_fields],
                );
                slot.extra = SlotExtraHandle::overflow(overflow_idx);
            } else {
                slot.extra = SlotExtraHandle::NONE;
            }
            slot.layout = layout.index;
            slot.occupied = true;
            slot.unique = u8::from(
                overflow_index.is_none() && layout.index != wings_abi::HEAP_LAYOUT_EMPTY_LIST,
            );
            slot.generation
        };
        self.mark_slot_occupied(index);
        self.allocated += 1;
        #[cfg(feature = "transfer-probe")]
        super::slot_probe::record_slow_new_slot(layout.index);
        if usize::from(self.free_hint) == index {
            self.free_hint = (index + 1) as u16;
        }
        Ok(Some(HeapRef {
            heap: self.identity,
            slot: index as u32,
            generation,
        }))
    }

    pub fn get(&self, reference: HeapRef, field: usize) -> Result<RecordValue, String> {
        let slot = self.validate(reference)?;
        if matches!(
            slot.layout,
            BYTES_LAYOUT | STRING_LAYOUT | MAP_LAYOUT | INT_SLICE_LAYOUT
        ) {
            return Err("non-record value is not a record".into());
        }
        let schema = &self.schemas[usize::from(slot.layout)];
        if field >= schema.count {
            return Err("record field index out of bounds".into());
        }
        let value = self.slot_field(slot, field);
        Ok(match schema.fields[field] {
            FieldType::Int => RecordValue::Int(value as i64),
            FieldType::Bool => RecordValue::Bool(value != 0),
            FieldType::Unit => RecordValue::Unit,
            FieldType::Ref => RecordValue::Ref(self.decode_reference(value)),
        })
    }

    pub(crate) fn has_layout(
        &self,
        reference: HeapRef,
        layout: RecordLayout,
    ) -> Result<bool, String> {
        self.schema(layout)?;
        Ok(self.validate(reference)?.layout == layout.index)
    }

    #[inline]
    pub(crate) fn inline_state_raw(&mut self) -> (*mut u8, *mut u64, u32, u32) {
        let cap = self.slots.len();
        (
            self.slots.as_mut_ptr().cast::<u8>(),
            self.free_bits.as_mut_ptr(cap),
            cap as u32,
            u32::from(self.free_hint),
        )
    }

    #[inline]
    pub(crate) fn commit_inline_allocs(&mut self, free_hint: u32, inline_allocs: u32) {
        let cap = self.slots.len() as u16;
        #[cfg(feature = "transfer-probe")]
        super::slot_probe::record_inline_commit(&self.slots, free_hint, inline_allocs);
        self.free_hint = (free_hint as u16).min(cap);
        self.allocated = self.allocated.saturating_add(inline_allocs as u16).min(cap);
    }

    pub fn stats(&self) -> HeapStats {
        let charges = self.charge_breakdown();
        HeapStats {
            capacity: self.slots.len(),
            allocated: usize::from(self.allocated),
            retired: usize::from(self.retired),
            layouts: usize::from(self.layout_count),
            collections: u64::from(self.collections),
            charged_bytes: charges.total_bytes(),
        }
    }

    pub(crate) fn has_free_slot(&self) -> bool {
        usize::from(self.allocated) + usize::from(self.retired) < self.slots.len()
    }

    /// A record can be allocated without collecting: a slot is free, or the
    /// elastic slot table has not reached its ceiling and `grow` can add more.
    pub(crate) fn has_slot_capacity(&self) -> bool {
        self.has_free_slot() || self.slots.len() < usize::from(self.max_capacity)
    }

    #[inline]
    pub(crate) fn is_expanded(&self) -> bool {
        self.slots.len() > usize::from(self.min_capacity)
    }

    #[inline]
    pub(crate) fn needs_hibernation(&self) -> bool {
        self.hibernate_needed && self.is_expanded()
    }

    /// Returns `true` when the heap is at a small steady working size (`<= 16`
    /// slots) and the old-generation live footprint already fills at least
    /// `cap / 2 - 2` slots (e.g. a 7-field `$State` sitting in 16 slots):
    /// shrinking back to 8 leaves only 1 free slot, causing every subsequent
    /// message with 2 temporaries to thrash `grow(8->16)` / `hibernate(16->8)`.
    #[inline]
    pub(crate) fn should_defer_small_hibernation(&self) -> bool {
        let cap = self.slots.len();
        if cap > 16 {
            return false;
        }
        let old_count = usize::from(self.allocated).saturating_sub(self.young_count());
        old_count >= 6
    }

    #[inline]
    pub(crate) fn mark_hibernate_needed(&mut self) {
        if self.is_expanded() {
            self.hibernate_needed = true;
        }
    }

    #[inline]
    pub(crate) fn clear_hibernate_needed(&mut self) {
        self.hibernate_needed = false;
    }

    #[inline]
    pub(crate) fn has_spare_overflow(&self) -> bool {
        self.overflow.has_spare()
    }

    #[inline]
    pub(super) fn slot_field(&self, slot: &Slot, index: usize) -> u64 {
        if index < INLINE_RECORD_FIELDS {
            slot.inline_fields[index]
        } else {
            let overflow_idx = slot
                .extra
                .overflow_index()
                .expect("wide record overflow handle");
            self.overflow.get(overflow_idx)[index - INLINE_RECORD_FIELDS]
        }
    }

    fn allocate_overflow_entry(&mut self, overflow_fields: usize) -> Result<u32, String> {
        let attempt = |heap: &mut Self| -> Result<u32, String> {
            heap.overflow.allocate(
                &heap.account,
                usize::from(heap.max_capacity),
                overflow_fields,
            )
        };
        match attempt(self) {
            Ok(index) => Ok(index),
            Err(_) if self.has_spare_buffers() => {
                self.drop_spare_buffer();
                attempt(self)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) fn schema(&self, layout: RecordLayout) -> Result<&Schema, String> {
        if layout.heap != self.identity || layout.index >= self.layout_count {
            return Err("record layout belongs to a different heap".into());
        }
        Ok(&self.schemas[usize::from(layout.index)])
    }

    pub(super) fn validate(&self, reference: HeapRef) -> Result<&Slot, String> {
        if reference.heap != self.identity {
            return Err("record reference belongs to a different heap".into());
        }
        self.slots
            .get(reference.slot as usize)
            .filter(|slot| slot.occupied && slot.generation == reference.generation)
            .ok_or_else(|| "stale record reference".into())
    }

    pub(crate) fn decode_reference(&self, encoded: u64) -> HeapRef {
        HeapRef {
            heap: self.identity,
            slot: encoded as u32,
            generation: (encoded >> 32) as u32,
        }
    }

    #[inline]
    pub(crate) fn pin_shared(&mut self, reference: HeapRef) {
        if reference.heap != self.identity {
            return;
        }
        if let Some(slot) = self.slots.get_mut(reference.slot as usize)
            && slot.occupied
            && slot.generation == reference.generation
        {
            slot.unique = 0;
        }
    }

    pub(crate) fn try_recycle_sole_leaf(&mut self, old_ref: HeapRef, new_ref: HeapRef) {
        if self.allocated != 2 || old_ref == new_ref {
            return;
        }
        let (old_idx, new_idx) = (old_ref.slot as usize, new_ref.slot as usize);
        let ok = self
            .slots
            .get(old_idx)
            .filter(|s| s.occupied && s.generation == old_ref.generation)
            .is_some_and(|s| self.layout_is_leaf(s.layout))
            && self
                .slots
                .get(new_idx)
                .filter(|s| s.occupied && s.generation == new_ref.generation)
                .is_some_and(|s| self.layout_is_leaf(s.layout));
        if ok {
            self.reclaim_slot_to_spares(old_idx);
        }
    }
}
