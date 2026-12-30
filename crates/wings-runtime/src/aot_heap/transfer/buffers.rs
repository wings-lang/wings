use super::*;

#[cfg(test)]
pub(crate) unsafe fn export_bytes(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    mask: u64,
) -> Result<BytePayload, u32> {
    // SAFETY: Caller preconditions match `export_buffers`.
    unsafe { export_buffers(context, arguments, mask, 0) }
}

pub(in crate::aot_heap) fn message_buffer_meta(
    heap: &AotHeap,
    reference: HeapRef,
    is_string: bool,
) -> Result<(&[u8], Option<u32>), u32> {
    if is_string {
        let (bytes, chars) = heap
            .heap
            .string_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        Ok((bytes, Some(chars as u32)))
    } else {
        let bytes = heap
            .heap
            .bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        Ok((bytes, None))
    }
}

pub(in crate::aot_heap) fn export_heap_buffers(
    ctx: &mut HeapContext<'_>,
    arguments: &mut [i64],
    refs: &[Option<HeapRef>],
    bytes_mask: u64,
    string_mask: u64,
    max_bytes: usize,
    overflow_status: u32,
) -> Result<BytePayload, u32> {
    let mask = bytes_mask | string_mask;
    if mask == 0 {
        return Ok(BytePayload::default());
    }
    let mut lengths = [0usize; 64];
    let mut char_lens = [None; 64];
    let mut total_bytes = 0usize;

    for (index, slot_ref) in refs.iter().enumerate() {
        if (mask & (1u64 << index)) == 0 {
            continue;
        }
        ctx.checkpoint(true)?;
        let reference = slot_ref.ok_or(STATUS_INVALID_ROOT)?;
        let is_string = (string_mask & (1u64 << index)) != 0;
        let (slice, chars) = message_buffer_meta(ctx.heap(), reference, is_string)?;
        let next_total = total_bytes.saturating_add(slice.len());
        if next_total > max_bytes {
            let (op, kind) = if ctx.stage() == crate::LimitStage::HostIo {
                ("hostcall_payload", crate::LimitKind::HostcallPayloadBytes)
            } else {
                ("export_buffer", crate::LimitKind::MessageBytes)
            };
            ctx.record_limit(op, kind, next_total as u64, max_bytes as u64, None);
            return Err(overflow_status);
        }
        total_bytes = next_total;
        lengths[index] = slice.len();
        char_lens[index] = chars;
    }

    let mut shared_mask = 0u64;
    let mut single = None;
    let mut shared_segs: Vec<SharedSegment> = Vec::new();
    let mut inline_length = 0usize;

    for (index, slot_ref) in refs.iter().enumerate() {
        let bit = 1u64 << index;
        if (mask & bit) == 0 {
            continue;
        }
        let len = lengths[index];
        let is_string = (string_mask & bit) != 0;
        if len >= crate::heap::SHARED_BYTES_THRESHOLD || (is_string && len > 0 && mask == bit) {
            let reference = slot_ref.expect("validated buffer ref");
            let promoted = crate::aot_heap::shared_transfer::share_bytes_for_transfer_ctx(
                ctx, reference, is_string, true,
            )?;
            if let Some(shared) = promoted {
                let segment = SharedSegment {
                    data: shared,
                    char_len: char_lens[index],
                };
                if total_bytes == len {
                    single = Some(segment);
                } else {
                    shared_segs
                        .try_reserve(1)
                        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
                    shared_segs.push(segment);
                }
                shared_mask |= bit;
                continue;
            }
        }
        inline_length += len;
    }

    let account = ctx.heap().account().clone();
    if let Some(seg) = single {
        let shared_len = seg.data.len();
        let payload = match BytePayload::from_shared_with_meta_bounded(
            &account,
            mask,
            string_mask,
            shared_mask,
            seg.data.clone(),
            seg.char_len,
            max_bytes,
        ) {
            Ok(p) => p,
            Err(_) => {
                ctx.drain_deferred_maps()?;
                ctx.heap_mut().heap.drop_spare_buffer();
                BytePayload::from_shared_with_meta_bounded(
                    &account,
                    mask,
                    string_mask,
                    shared_mask,
                    seg.data,
                    seg.char_len,
                    max_bytes,
                )
                .map_err(|_| {
                    ctx.record_slot_or_byte_exhausted("export_buffer", shared_len as u64);
                    STATUS_HEAP_EXHAUSTED
                })?
            }
        };
        for (index, argument) in arguments.iter_mut().enumerate() {
            let bit = 1u64 << index;
            if (mask & bit) != 0 {
                *argument = ListPayload::encode(
                    0,
                    if (shared_mask & bit) != 0 {
                        shared_len
                    } else {
                        0
                    },
                );
            }
        }
        return Ok(payload);
    }

    let mut payload = if shared_mask != 0 {
        let boxed = shared_segs.into_boxed_slice();
        match BytePayload::try_from_mixed_segments_bounded(
            &account,
            mask,
            string_mask,
            shared_mask,
            inline_length,
            boxed,
            max_bytes,
        ) {
            Ok(p) => p,
            Err((_, boxed)) => {
                ctx.drain_deferred_maps()?;
                ctx.heap_mut().heap.drop_spare_buffer();
                BytePayload::from_mixed_segments_bounded(
                    &account,
                    mask,
                    string_mask,
                    shared_mask,
                    inline_length,
                    boxed,
                    max_bytes,
                )
                .map_err(|_| {
                    ctx.record_slot_or_byte_exhausted("export_buffer", total_bytes as u64);
                    STATUS_HEAP_EXHAUSTED
                })?
            }
        }
    } else {
        let mut p = match BytePayload::new_bounded(&account, mask, inline_length, max_bytes) {
            Ok(p) => p,
            Err(_) => {
                ctx.drain_deferred_maps()?;
                ctx.heap_mut().heap.drop_spare_buffer();
                BytePayload::new_bounded(&account, mask, inline_length, max_bytes).map_err(
                    |err| {
                        ctx.record_runtime_error("export_buffer", err);
                        STATUS_HEAP_EXHAUSTED
                    },
                )?
            }
        };
        p.string_mask = string_mask;
        p.validated_utf8_mask = string_mask;
        // Single-field inline strings keep their export-time character count
        // so receivers over any channel — direct messages, `ask` replies, or
        // record fields — never rescan UTF-8 after copying the bytes.
        if mask.count_ones() == 1 {
            let index = mask.trailing_zeros() as usize;
            p.char_len = char_lens[index];
        }
        p
    };

    for (index, argument) in arguments.iter_mut().enumerate() {
        let bit = 1u64 << index;
        if (mask & bit) == 0 {
            continue;
        }
        let len = lengths[index];
        if (shared_mask & bit) != 0 {
            *argument = ListPayload::encode(0, len);
            continue;
        }
        let reference = refs[index].expect("validated inline ref");
        let is_string = (string_mask & bit) != 0;
        let start = payload.data.len();
        let mut offset = 0;
        while offset < len {
            let batch_chunks = ctx.checkpoint_byte_batch(len - offset)?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(len);
            let (bytes, _) = message_buffer_meta(ctx.heap(), reference, is_string)?;
            payload.data.extend_from_slice(&bytes[offset..end]);
            offset = end;
        }
        *argument = ListPayload::encode(start, len);
        #[cfg(feature = "transfer-probe")]
        crate::allocator::record_payload_copy(len);
    }
    Ok(payload)
}

pub(crate) unsafe fn export_buffers(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    bytes_mask: u64,
    string_mask: u64,
) -> Result<BytePayload, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    unsafe {
        export_buffers_with_stage(
            context,
            arguments,
            bytes_mask,
            string_mask,
            None,
            wings_abi::STATUS_SEND_REJECTED,
            crate::LimitStage::Send,
        )
    }
}

pub(crate) unsafe fn export_buffers_with_stage(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    bytes_mask: u64,
    string_mask: u64,
    max_bytes_override: Option<usize>,
    overflow_status: u32,
    stage: crate::LimitStage,
) -> Result<BytePayload, u32> {
    let mask = bytes_mask | string_mask;
    if arguments.len() > 64
        || (bytes_mask & string_mask) != 0
        || (arguments.len() < 64 && (mask >> arguments.len()) != 0)
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    if mask == 0 {
        return Ok(BytePayload::default());
    }
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context) }
        .map_err(|_| STATUS_INVALID_ROOT)?
        .with_stage(stage);
    let max_bytes = max_bytes_override.unwrap_or_else(|| ctx.heap().transfer_budget().max_bytes);
    let mut refs = [None; 64];
    {
        let heap = ctx.heap();
        for (index, &arg) in arguments.iter().enumerate() {
            if (mask & (1u64 << index)) != 0 {
                let reference = heap
                    .heap
                    .import_reference(arg as u64)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                refs[index] = Some(reference);
            }
        }
    }
    export_heap_buffers(
        &mut ctx,
        arguments,
        &refs[..arguments.len()],
        bytes_mask,
        string_mask,
        max_bytes,
        overflow_status,
    )
}
