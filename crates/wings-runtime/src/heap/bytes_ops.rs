use super::*;

pub(crate) enum ShareBufferState {
    NotShareable,
    AlreadyShared(SharedBytes),
    CanReuseExact { len: usize },
    NeedsChunkedCopy { len: usize },
}

impl RecordHeap {
    pub(crate) fn take_spare_bytes(&mut self, length: usize) -> Option<ByteBuffer> {
        if length == 0 {
            return None;
        }
        #[cfg(feature = "transfer-probe")]
        super::spare_probe::record_take_attempt(length);
        let wanted_bytes = length as u64;
        let spares = self.spare_buffers.as_deref_mut()?;
        let pos = spares.iter().position(|buf| {
            buf.is_owned_with_capacity(length) && u64::from(buf.charged_bytes) == wanted_bytes
        })?;
        let mut buf = spares.remove(pos);
        buf.clear_if_owned();
        #[cfg(feature = "transfer-probe")]
        super::spare_probe::record_take_hit(length);
        Some(buf.into_byte_buffer(self.identity, &self.account))
    }

    pub(crate) fn prepare_bytes(&self, length: usize) -> Result<ByteBuffer, String> {
        if length > MAX_BYTES {
            return Err(crate::RuntimeError::ByteBufferTooLarge.into());
        }
        let charge = self.account.reserve(Resources {
            bytes: length as u64,
            ..Resources::default()
        })?;
        let mut data = Vec::new();
        data.try_reserve_exact(length)
            .map_err(|error| error.to_string())?;
        if data.capacity() != length {
            return Err("allocator changed byte buffer capacity".into());
        }
        Ok(ByteBuffer {
            storage: ByteStorage::Owned(data),
            heap: self.identity,
            _charge: charge,
        })
    }

    pub(crate) fn prepare_shared_bytes(&self, shared: SharedBytes) -> Result<ByteBuffer, String> {
        let length = shared.len();
        if length > MAX_BYTES {
            return Err(crate::RuntimeError::ByteBufferTooLarge.into());
        }
        let charge = self.account.reserve(Resources {
            bytes: length as u64,
            ..Resources::default()
        })?;
        Ok(ByteBuffer {
            storage: ByteStorage::Shared(shared),
            heap: self.identity,
            _charge: charge,
        })
    }

    #[cfg(test)]
    pub(crate) fn share_bytes(
        &mut self,
        reference: HeapRef,
        is_string: bool,
    ) -> Result<Option<SharedBytes>, String> {
        self.share_buffer(reference, is_string, None)
    }

    fn state_holds_buffer(&self, state: HeapRef, reference: HeapRef) -> bool {
        if state == reference {
            return true;
        }
        let Ok(slot) = self.validate(state) else {
            return false;
        };
        if matches!(
            slot.layout,
            BYTES_LAYOUT | STRING_LAYOUT | MAP_LAYOUT | INT_SLICE_LAYOUT
        ) {
            return false;
        }
        let schema = &self.schemas[usize::from(slot.layout)];
        (0..schema.count).any(|index| {
            schema.fields[index] == FieldType::Ref
                && self.slot_field(slot, index) == reference.encoded()
        })
    }

    /// Inspects a managed buffer without mutating it to decide whether it is
    /// already shared, can reuse its exact-capacity `Vec<u8>` in O(1), or needs
    /// a peak-reserved chunked copy.
    pub(crate) fn prepare_share_buffer(
        &self,
        reference: HeapRef,
        is_string: bool,
        committed: Option<HeapRef>,
    ) -> Result<ShareBufferState, String> {
        let slot = self.validate(reference)?;
        let expected = if is_string {
            STRING_LAYOUT
        } else {
            BYTES_LAYOUT
        };
        if slot.layout != expected {
            return Err(if is_string {
                "expected a UTF-8 string".into()
            } else {
                "expected a byte buffer".into()
            });
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied byte buffer".to_string())?;
        let buffer = self
            .buffers
            .get(buf_idx)
            .ok_or_else(|| "missing occupied byte buffer".to_string())?;
        if buffer.len() < SHARED_BYTES_THRESHOLD
            && !(is_string
                && committed.is_some_and(|state| {
                    matches!(buffer.storage, ByteStorage::Shared(_))
                        || self.state_holds_buffer(state, reference)
                }))
        {
            return Ok(ShareBufferState::NotShareable);
        }
        match &buffer.storage {
            ByteStorage::Shared(shared) => Ok(ShareBufferState::AlreadyShared(shared.clone())),
            ByteStorage::View(..) => Ok(ShareBufferState::NotShareable),
            ByteStorage::Owned(vec) => {
                if vec.capacity() == vec.len() {
                    Ok(ShareBufferState::CanReuseExact { len: vec.len() })
                } else {
                    Ok(ShareBufferState::NeedsChunkedCopy { len: vec.len() })
                }
            }
        }
    }

    /// Promotes an exact-capacity owned buffer into `SharedBytes` in O(1)
    /// without copying its payload.
    pub(crate) fn promote_exact_shared(
        &mut self,
        reference: HeapRef,
        is_string: bool,
    ) -> Result<SharedBytes, String> {
        let slot = self.validate(reference)?;
        let expected = if is_string {
            STRING_LAYOUT
        } else {
            BYTES_LAYOUT
        };
        if slot.layout != expected {
            return Err(if is_string {
                "expected a UTF-8 string".into()
            } else {
                "expected a byte buffer".into()
            });
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied byte buffer".to_string())?;
        let (shared, excess) = {
            let buffer = self
                .buffers
                .get_mut(buf_idx)
                .ok_or_else(|| "missing occupied byte buffer".to_string())?;
            let shared = match buffer.try_reuse_shared() {
                Ok(Some(shared)) => shared,
                _ => return Err("buffer is no longer exact-capacity owned".into()),
            };
            let excess = u64::from(buffer.charged_bytes).saturating_sub(shared.len() as u64);
            if excess > 0 {
                buffer.charged_bytes = shared.len() as u32;
            }
            (shared, excess)
        };
        if excess > 0 {
            self.buffer_bytes -= excess as u32;
            self.account.refund_bytes(excess);
        }
        self.slots[reference.slot as usize].inline_fields[0] = shared.as_ptr() as usize as u64;
        self.slots[reference.slot as usize].unique = 0;
        Ok(shared)
    }

    /// Commits a chunk-copied `SharedBytes` into `reference`, freeing the prior
    /// owned storage and refunding any slack quota.
    pub(crate) fn commit_shared_copy(
        &mut self,
        reference: HeapRef,
        is_string: bool,
        shared: SharedBytes,
    ) -> Result<SharedBytes, String> {
        let slot = self.validate(reference)?;
        let expected = if is_string {
            STRING_LAYOUT
        } else {
            BYTES_LAYOUT
        };
        if slot.layout != expected {
            return Err(if is_string {
                "expected a UTF-8 string".into()
            } else {
                "expected a byte buffer".into()
            });
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied byte buffer".to_string())?;
        let excess = {
            let buffer = self
                .buffers
                .get_mut(buf_idx)
                .ok_or_else(|| "missing occupied byte buffer".to_string())?;
            buffer.install_shared_copy(shared.clone())
        };
        if excess > 0 {
            self.buffer_bytes -= excess as u32;
            self.account.refund_bytes(excess);
        }
        self.slots[reference.slot as usize].inline_fields[0] = shared.as_ptr() as usize as u64;
        self.slots[reference.slot as usize].unique = 0;
        Ok(shared)
    }

    #[cfg(test)]
    pub(crate) fn share_buffer(
        &mut self,
        reference: HeapRef,
        is_string: bool,
        committed: Option<HeapRef>,
    ) -> Result<Option<SharedBytes>, String> {
        match self.prepare_share_buffer(reference, is_string, committed)? {
            ShareBufferState::NotShareable => Ok(None),
            ShareBufferState::AlreadyShared(shared) => Ok(Some(shared)),
            ShareBufferState::CanReuseExact { .. } => {
                self.promote_exact_shared(reference, is_string).map(Some)
            }
            ShareBufferState::NeedsChunkedCopy { .. } => {
                let slot = self.validate(reference)?;
                let buf_idx = slot
                    .extra
                    .buffer_index()
                    .ok_or_else(|| "missing occupied byte buffer".to_string())?;
                let (shared, excess) = {
                    let buffer = self
                        .buffers
                        .get_mut(buf_idx)
                        .ok_or_else(|| "missing occupied byte buffer".to_string())?;
                    let Some(shared) = buffer.promote_shared() else {
                        return Ok(None);
                    };
                    let excess =
                        u64::from(buffer.charged_bytes).saturating_sub(shared.len() as u64);
                    if excess > 0 {
                        buffer.charged_bytes = shared.len() as u32;
                    }
                    (shared, excess)
                };
                if excess > 0 {
                    self.buffer_bytes -= excess as u32;
                    self.account.refund_bytes(excess);
                }
                self.slots[reference.slot as usize].inline_fields[0] =
                    shared.as_ptr() as usize as u64;
                self.slots[reference.slot as usize].unique = 0;
                Ok(Some(shared))
            }
        }
    }

    pub(crate) fn try_replace_bytes_in_place(
        &mut self,
        reference: HeapRef,
        offset: usize,
        width: usize,
        value: u64,
    ) -> Option<[u8; 8]> {
        let slot = self.validate(reference).ok()?;
        if slot.layout != BYTES_LAYOUT {
            return None;
        }
        if slot.unique == 0 {
            return None;
        }
        let buf_idx = slot.extra.buffer_index()?;
        let buffer = self.buffers.get_mut(buf_idx)?;
        let ByteStorage::Owned(vec) = &mut buffer.storage else {
            return None;
        };
        if width == 0 || width > 8 {
            return None;
        }
        let end = offset.checked_add(width)?;
        if end > vec.len() {
            return None;
        }
        let mut saved = [0u8; 8];
        saved[..width].copy_from_slice(&vec[offset..end]);
        // Writes follow the big-endian contract of i64_at/set_i64: the value's
        // low `width` bytes, most significant first. Widths 2–7 previously
        // wrote only the single lowest byte while the restore path copied all
        // `width` bytes back.
        vec[offset..end].copy_from_slice(&value.to_be_bytes()[8 - width..]);
        Some(saved)
    }

    pub(crate) fn restore_bytes_in_place(
        &mut self,
        reference: HeapRef,
        offset: usize,
        width: usize,
        saved: &[u8; 8],
    ) {
        let Ok(slot) = self.validate(reference) else {
            return;
        };
        if slot.layout != BYTES_LAYOUT {
            return;
        }
        let Some(buf_idx) = slot.extra.buffer_index() else {
            return;
        };
        let Some(buffer) = self.buffers.get_mut(buf_idx) else {
            return;
        };
        if let ByteStorage::Owned(vec) = &mut buffer.storage
            && let Some(target) = vec.get_mut(offset..offset + width)
        {
            target.copy_from_slice(&saved[..width]);
        }
    }

    /// Promotes an immutable scalar cons-list head slot (`HEAP_LAYOUT_CONS_LIST`)
    /// in place into a shared `INT_SLICE_LAYOUT` slot backed by `shared`, so
    /// subsequent fanout sends of the same list reuse the `Arc<[u8]>` with zero
    /// copy and zero allocation. Best-effort: returns `false` if quota/pool fails.
    pub(crate) fn try_promote_cons_to_int_slice(
        &mut self,
        encoded: u64,
        shared: SharedBytes,
        len: usize,
    ) -> bool {
        let Ok(reference) = self.import_reference(encoded) else {
            return false;
        };
        let slot_idx = reference.slot as usize;
        let slot = &self.slots[slot_idx];
        if slot.layout != wings_abi::HEAP_LAYOUT_CONS_LIST || !slot.extra.is_none() {
            return false;
        }
        let Ok(buffer) = self.prepare_shared_bytes(shared) else {
            return false;
        };
        let ptr = buffer.as_slice().as_ptr() as usize as u64;
        let Ok((buf_index, buf_bytes)) = self.buffers.insert(buffer) else {
            return false;
        };
        let slot = &mut self.slots[slot_idx];
        slot.inline_fields = [ptr, len as u64];
        slot.extra = SlotExtraHandle::buffer(buf_index);
        slot.layout = INT_SLICE_LAYOUT;
        slot.unique = 0;
        self.buffer_bytes += buf_bytes as u32;
        true
    }

    pub(crate) fn allocate_int_slice_tail_chunk(
        &mut self,
        source: HeapRef,
        start: usize,
        len: usize,
        cursor: &mut usize,
        allow_grow: bool,
    ) -> Result<SlotAlloc<HeapRef>, String> {
        debug_assert!(len > 0);
        let source_slot = self.validate(source)?;
        if source_slot.layout != INT_SLICE_LAYOUT {
            return Err("expected an int slice".into());
        }
        // Always point directly at the owning root slot (`extra.buffer_index().is_some()`),
        // keeping tail chains O(1) depth and never inserting into `self.buffers`.
        let owner_encoded = if source_slot.extra.buffer_index().is_some() {
            source.encoded()
        } else {
            let owner = self.decode_reference(source_slot.inline_fields[0]);
            self.validate(owner)?;
            owner.encoded()
        };
        let index = match self.find_free_slot(*cursor, (*cursor + WORK_CHUNK).min(self.slots.len()))
        {
            Some(index) => index,
            None => {
                let end = (*cursor + WORK_CHUNK).min(self.slots.len());
                *cursor = end;
                if end == self.slots.len() {
                    if !allow_grow {
                        return Ok(SlotAlloc::NeedGc);
                    }
                    if self.slots.len() < self.max_capacity() {
                        self.grow()?;
                        self.find_free_slot(0, self.slots.len())
                            .ok_or(crate::RuntimeError::HeapCapacityExhausted)?
                    } else {
                        return Err(crate::RuntimeError::HeapCapacityExhausted.into());
                    }
                } else {
                    return Ok(SlotAlloc::Yield);
                }
            }
        };
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields = [owner_encoded, ((start as u64) << 32) | (len as u64)];
            slot.extra = SlotExtraHandle::NONE;
            slot.layout = INT_SLICE_LAYOUT;
            slot.occupied = true;
            slot.unique = 0;
            slot.generation
        };
        self.mark_slot_occupied(index);
        self.allocated += 1;
        #[cfg(feature = "transfer-probe")]
        super::slot_probe::record_slow_new_slot(INT_SLICE_LAYOUT);
        self.free_hint = (index + 1) as u32;
        Ok(SlotAlloc::Done(HeapRef {
            heap: self.identity,
            slot: index as u32,
            generation,
        }))
    }

    pub(crate) fn allocate_int_slice_chunk_opt(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        start: usize,
        len: usize,
        cursor: &mut usize,
        allow_grow: bool,
    ) -> Result<SlotAlloc<HeapRef>, String> {
        debug_assert!(len > 0);
        let outcome =
            self.allocate_bytes_chunk_opt(buffer, cursor, allow_grow, INT_SLICE_LAYOUT)?;
        if let SlotAlloc::Done(reference) = outcome {
            let slot = &mut self.slots[reference.slot as usize];
            let ptr = slot.inline_fields[0];
            slot.inline_fields = [ptr, ((start as u64) << 32) | (len as u64)];
            slot.unique = 0;
        }
        Ok(outcome)
    }

    #[inline]
    fn int_slice_owner_buffer(&self, slot: &Slot) -> Result<u32, String> {
        if let Some(buf_idx) = slot.extra.buffer_index() {
            Ok(buf_idx)
        } else {
            let owner = self.validate(self.decode_reference(slot.inline_fields[0]))?;
            owner
                .extra
                .buffer_index()
                .ok_or_else(|| "missing occupied int slice buffer".to_string())
        }
    }

    #[inline]
    #[allow(clippy::type_complexity)]
    pub(crate) fn int_slice_view(
        &self,
        reference: HeapRef,
    ) -> Result<Option<(&[u8], usize, usize)>, String> {
        let slot = self.validate(reference)?;
        if slot.layout != INT_SLICE_LAYOUT {
            return Ok(None);
        }
        let buf_idx = self.int_slice_owner_buffer(slot)?;
        let bytes = self
            .buffers
            .get(buf_idx)
            .ok_or_else(|| "missing occupied int slice buffer".to_string())?
            .as_slice();
        let meta = slot.inline_fields[1];
        let start = (meta >> 32) as usize;
        let len = (meta as u32) as usize;
        Ok(Some((bytes, start, len)))
    }

    #[inline]
    #[allow(clippy::type_complexity)]
    pub(crate) fn int_slice_shared(
        &self,
        reference: HeapRef,
    ) -> Result<Option<(SharedBytes, usize, usize)>, String> {
        let slot = self.validate(reference)?;
        if slot.layout != INT_SLICE_LAYOUT {
            return Ok(None);
        }
        let buf_idx = self.int_slice_owner_buffer(slot)?;
        let stored = self
            .buffers
            .get(buf_idx)
            .ok_or_else(|| "missing occupied int slice buffer".to_string())?;
        let ByteStorage::Shared(shared) = &stored.storage else {
            return Ok(None);
        };
        let meta = slot.inline_fields[1];
        let start = (meta >> 32) as usize;
        let len = (meta as u32) as usize;
        Ok(Some((shared.clone(), start, len)))
    }

    #[inline]
    pub(crate) fn is_bytes(&self, reference: HeapRef) -> bool {
        self.validate(reference)
            .is_ok_and(|slot| slot.layout == BYTES_LAYOUT && slot.extra.buffer_index().is_some())
    }

    pub(crate) fn bytes(&self, reference: HeapRef) -> Result<&[u8], String> {
        let slot = self.validate(reference)?;
        if slot.layout != BYTES_LAYOUT {
            return Err("expected a byte buffer".into());
        }
        let buf_idx = slot
            .extra
            .buffer_index()
            .ok_or_else(|| "missing occupied byte buffer".to_string())?;
        Ok(self
            .buffers
            .get(buf_idx)
            .ok_or_else(|| "missing occupied byte buffer".to_string())?
            .as_slice())
    }

    pub(crate) fn allocate_bytes_chunk(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        cursor: &mut usize,
    ) -> Result<Option<HeapRef>, String> {
        match self.allocate_bytes_chunk_opt(buffer, cursor, true, BYTES_LAYOUT)? {
            SlotAlloc::Done(reference) => Ok(Some(reference)),
            SlotAlloc::Yield => Ok(None),
            SlotAlloc::NeedGc => Err(crate::RuntimeError::HeapCapacityExhausted.into()),
        }
    }

    pub(crate) fn allocate_bytes_chunk_opt(
        &mut self,
        buffer: &mut Option<ByteBuffer>,
        cursor: &mut usize,
        allow_grow: bool,
        layout: u16,
    ) -> Result<SlotAlloc<HeapRef>, String> {
        let data = buffer.as_ref().ok_or("missing byte buffer")?;
        if data.heap != self.identity {
            return Err("byte buffer belongs to a different heap".into());
        }
        let expected_charge = match data.storage {
            ByteStorage::View(..) => 0,
            _ => data.storage.backing_len() as u64,
        };
        if expected_charge != data._charge.amount().bytes {
            return Err("incomplete byte buffer".into());
        }
        let is_owned = matches!(data.storage, ByteStorage::Owned(_));
        let end = (*cursor + WORK_CHUNK).min(self.slots.len());
        let index = match self.find_free_slot(*cursor, end) {
            Some(index) => index,
            None => {
                *cursor = end;
                if end == self.slots.len() {
                    if !allow_grow {
                        return Ok(SlotAlloc::NeedGc);
                    }
                    if self.slots.len() < self.max_capacity() {
                        self.grow()?;
                        self.find_free_slot(0, self.slots.len())
                            .ok_or(crate::RuntimeError::HeapCapacityExhausted)?
                    } else {
                        return Err(crate::RuntimeError::HeapCapacityExhausted.into());
                    }
                } else {
                    return Ok(SlotAlloc::Yield);
                }
            }
        };
        let buf = buffer.take().ok_or("missing byte buffer")?;
        let (data_ptr, data_len) = {
            let slice = buf.as_slice();
            (slice.as_ptr() as usize as u64, slice.len() as u64)
        };
        let (buf_index, buf_bytes) = self.buffers.insert(buf)?;
        let generation = {
            let slot = &mut self.slots[index];
            slot.inline_fields = [data_ptr, data_len];
            slot.extra = SlotExtraHandle::buffer(buf_index);
            slot.layout = layout;
            slot.occupied = true;
            slot.unique = u8::from(is_owned);
            slot.generation
        };
        self.mark_slot_occupied(index);
        self.buffer_bytes += buf_bytes as u32;
        self.allocated += 1;
        #[cfg(feature = "transfer-probe")]
        super::slot_probe::record_slow_new_slot(layout);
        self.free_hint = (index + 1) as u32;
        Ok(SlotAlloc::Done(HeapRef {
            heap: self.identity,
            slot: index as u32,
            generation,
        }))
    }
}
