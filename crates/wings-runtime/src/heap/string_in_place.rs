//! In-place string growth and slack trimming on uniquely owned
//! `STRING_LAYOUT` slots.

use super::{
    ByteBuffer, ByteStorage, HeapRef, MAX_BYTES, RecordHeap, STRING_LAYOUT, SlotAlloc,
    advance_generation,
};
use crate::Resources;

impl RecordHeap {
    #[inline]
    pub(crate) fn pack_string_meta(byte_len: usize, char_len: usize) -> u64 {
        debug_assert!(char_len <= byte_len);
        ((char_len as u64) << 32) | (byte_len as u64)
    }

    pub(crate) fn string_bytes(&self, reference: HeapRef) -> Result<&[u8], String> {
        Ok(self.string_view(reference)?.0)
    }

    #[inline]
    pub(super) fn string_bytes_parts<'a>(
        slots: &[super::Slot],
        buffers: &'a super::BufferStorage,
        encoded: u64,
    ) -> Option<&'a [u8]> {
        let slot = slots.get(encoded as u32 as usize)?;
        if !slot.occupied
            || slot.generation != (encoded >> 32) as u32
            || slot.layout != STRING_LAYOUT
        {
            return None;
        }
        Some(buffers.get(slot.extra.buffer_index()?)?.as_slice())
    }

    #[inline]
    pub(crate) fn string_char_len(&self, reference: HeapRef) -> Result<usize, String> {
        let slot = self.validate(reference)?;
        if slot.layout != STRING_LAYOUT {
            return Err("expected a UTF-8 string".into());
        }
        if slot.extra.buffer_index().is_none() {
            return Err("missing occupied string buffer".into());
        }
        Ok((slot.inline_fields[1] >> 32) as usize)
    }

    #[inline]
    pub(crate) fn string_view(&self, reference: HeapRef) -> Result<(&[u8], usize), String> {
        let slot = self.validate(reference)?;
        if slot.layout != STRING_LAYOUT {
            return Err("expected a UTF-8 string".into());
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied string buffer".to_string())?;
        let bytes = self
            .buffers
            .get(buf_idx)
            .ok_or_else(|| "missing occupied string buffer".to_string())?
            .as_slice();
        let char_len = (slot.inline_fields[1] >> 32) as usize;
        Ok((bytes, char_len))
    }

    pub(crate) fn allocate_string_chunk(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        char_len: usize,
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        match self.allocate_string_chunk_opt(buffer, char_len, cursor, true)? {
            SlotAlloc::Done(reference) => Ok(Some(reference)),
            SlotAlloc::Yield => Ok(None),
            SlotAlloc::NeedGc => Err(crate::RuntimeError::HeapCapacityExhausted.into()),
        }
    }

    pub(crate) fn allocate_string_chunk_opt(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        char_len: usize,
        cursor: &mut usize,
        allow_grow: bool,
    ) -> Result<SlotAlloc<HeapRef>, String> {
        let outcome = self.allocate_bytes_chunk_opt(buffer, cursor, allow_grow, STRING_LAYOUT)?;
        if let SlotAlloc::Done(reference) = outcome {
            let slot = &mut self.slots[reference.slot as usize];
            let byte_len = slot.inline_fields[1] as usize;
            slot.inline_fields[1] = Self::pack_string_meta(byte_len, char_len);
        }
        Ok(outcome)
    }

    /// Perceus in-place amortized append on a uniquely-owned `STRING_LAYOUT` slot.
    /// Cheap pre-check for `try_append_string_in_place`: returns `false` when
    /// the append would certainly decline (stale, shared, non-string, or
    /// non-owned storage), so callers can skip staging the appended bytes.
    pub(crate) fn can_append_string_in_place(&self, reference: HeapRef) -> bool {
        if reference.heap != self.identity {
            return false;
        }
        let Some(slot) = self.slots.get(reference.slot as usize) else {
            return false;
        };
        if !slot.occupied
            || slot.generation != reference.generation
            || slot.layout != STRING_LAYOUT
            || slot.unique == 0
            || advance_generation(slot.generation, self.wrap_generations()) == 0
        {
            return false;
        }
        slot.extra
            .buffer_index()
            .and_then(|index| self.buffers.get(index))
            .is_some_and(|stored| matches!(stored.storage, ByteStorage::Owned(_)))
    }

    pub(crate) fn try_append_string_in_place(
        &mut self,
        reference: HeapRef,
        append_bytes: &[u8],
        append_chars: usize,
    ) -> Result<Option<HeapRef>, String> {
        if reference.heap != self.identity {
            return Ok(None);
        }
        let idx = reference.slot as usize;
        let Some(slot) = self.slots.get(idx) else {
            return Ok(None);
        };
        if !slot.occupied
            || slot.generation != reference.generation
            || slot.layout != STRING_LAYOUT
            || slot.unique == 0
        {
            return Ok(None);
        }
        let next_gen = advance_generation(slot.generation, self.wrap_generations());
        if next_gen == 0 {
            return Ok(None);
        }
        let Some(buf_idx) = slot.extra.buffer_index() else {
            return Ok(None);
        };
        let old_chars = (slot.inline_fields[1] >> 32) as usize;
        let Some(stored) = self.buffers.get_mut(buf_idx) else {
            return Ok(None);
        };
        let ByteStorage::Owned(vec) = &mut stored.storage else {
            return Ok(None);
        };
        let old_len = vec.len();
        let Some(new_len) = old_len
            .checked_add(append_bytes.len())
            .filter(|&n| n <= MAX_BYTES)
        else {
            return Err("string exceeds 4 MiB".into());
        };
        let cur_charged = stored.charged_bytes as usize;
        if new_len > cur_charged {
            let desired_cap = cur_charged
                .saturating_mul(2)
                .max(new_len)
                .clamp(64, MAX_BYTES);
            let (target_cap, charge) = match self.account.reserve(Resources {
                bytes: (desired_cap - cur_charged) as u64,
                ..Resources::default()
            }) {
                Ok(c) => (desired_cap, c),
                Err(_) if desired_cap > new_len => {
                    let c = self.account.reserve(Resources {
                        bytes: (new_len - cur_charged) as u64,
                        ..Resources::default()
                    })?;
                    (new_len, c)
                }
                Err(err) => return Err(err.into()),
            };
            if vec.capacity() < target_cap && vec.try_reserve_exact(target_cap - old_len).is_err() {
                return Err("string buffer reallocation failed".into());
            }
            // Charging is exact-capacity across the heap (see `prepare_bytes`):
            // allocator slack above the requested capacity would leave the
            // buffer both over-capacity for its charge and invisible to
            // exact-size spare-buffer reuse, so treat it as a hard failure.
            // Refresh the cached raw pointer first so the live slot never
            // retains a dangling pointer to the pre-realloc allocation.
            let current_ptr = vec.as_ptr() as usize as u64;
            if vec.capacity() != target_cap {
                self.slots[idx].inline_fields[0] = current_ptr;
                return Err("allocator changed string buffer capacity".into());
            }
            let delta = charge.into_raw_bytes();
            stored.charged_bytes = target_cap as u32;
            self.buffer_bytes += delta as u32;
        }
        vec.extend_from_slice(append_bytes);
        let new_ptr = vec.as_ptr() as usize as u64;
        let slot = &mut self.slots[idx];
        slot.inline_fields = [
            new_ptr,
            Self::pack_string_meta(new_len, old_chars + append_chars),
        ];
        slot.generation = next_gen;
        slot.unique = 1;
        Ok(Some(HeapRef {
            heap: self.identity,
            slot: reference.slot,
            generation: next_gen,
        }))
    }

    pub(crate) fn shrink_string_slack(&mut self, reference: HeapRef) -> bool {
        if reference.heap != self.identity {
            return false;
        }
        let Some(slot) = self.slots.get(reference.slot as usize) else {
            return false;
        };
        if !slot.occupied || slot.generation != reference.generation {
            return false;
        }
        let Some(buf_idx) = slot.extra.buffer_index() else {
            return false;
        };
        let (new_ptr, excess) = {
            let Some(stored) = self.buffers.get_mut(buf_idx) else {
                return false;
            };
            let ByteStorage::Owned(vec) = &mut stored.storage else {
                return false;
            };
            let len = vec.len();
            if u64::from(stored.charged_bytes) == len as u64 {
                return false;
            }
            vec.shrink_to_fit();
            // `shrink_to_fit` may stop above `len`; reconcile the charge with
            // the actual capacity so per-buffer accounting always matches the
            // exact allocation it pays for.
            let capacity = u32::try_from(vec.capacity()).expect("string capacity fits in u32");
            let excess = u64::from(stored.charged_bytes).saturating_sub(u64::from(capacity));
            if capacity < stored.charged_bytes {
                stored.charged_bytes = capacity;
            }
            (vec.as_ptr() as usize as u64, excess)
        };
        self.slots[reference.slot as usize].inline_fields[0] = new_ptr;
        self.buffer_bytes -= excess as u32;
        self.account.refund_bytes(excess);
        true
    }
}
