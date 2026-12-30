use super::*;

impl RecordHeap {
    /// Returns the byte delta required for the next elastic slot-table growth,
    /// or `0` if the heap has already reached `max_capacity()`.
    pub(crate) fn next_grow_bytes(&self) -> u64 {
        let old_cap = self.slots.len();
        if old_cap >= self.max_capacity() {
            return 0;
        }
        let next_pow2 = old_cap
            .checked_next_power_of_two()
            .filter(|&p| p > old_cap)
            .unwrap_or_else(|| old_cap.saturating_mul(2));
        let new_cap = next_pow2
            .max(old_cap.saturating_add(1))
            .min(self.max_capacity());
        let old_bytes = Self::table_bytes(old_cap, self.schemas.owned_len());
        let new_bytes = Self::table_bytes(new_cap, self.schemas.owned_len());
        new_bytes.saturating_sub(old_bytes) as u64
    }

    pub fn grow(&mut self) -> Result<usize, String> {
        let old_cap = self.slots.len();
        if old_cap >= self.max_capacity() {
            return Err(crate::RuntimeError::HeapCapacityExhausted.into());
        }
        let delta_bytes = self.next_grow_bytes();
        let next_pow2 = old_cap
            .checked_next_power_of_two()
            .filter(|&p| p > old_cap)
            .unwrap_or_else(|| old_cap.saturating_mul(2));
        let new_cap = next_pow2
            .max(old_cap.saturating_add(1))
            .min(self.max_capacity());
        let delta_charge = match self.account.reserve(Resources {
            bytes: delta_bytes,
            ..Resources::default()
        }) {
            Ok(charge) => charge,
            Err(err) => {
                // Remember quota pressure so the allocation retry's collection
                // can reclaim table bytes immediately instead of deferring.
                self.flags |= Self::FLAG_SHRINK_PRESSURE;
                return Err(err.into());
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
        self.free_hint = self.free_hint.min(old_cap as u32);
        self.set_hibernate_needed(true);
        if self.flags & Self::FLAG_SHRINK_PENDING_GROW != 0 {
            self.shrink_backoff = self
                .shrink_backoff
                .saturating_mul(2)
                .min(Self::ACTIVE_SHRINK_MAX_DEFERRALS);
            self.flags &= !Self::FLAG_SHRINK_PENDING_GROW;
        }
        self.flags &= !Self::FLAG_SHRINK_PRESSURE;
        self.shrink_deferrals = self.shrink_backoff;
        Ok(new_cap)
    }
}
