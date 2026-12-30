use super::context::HeapContext;
use super::hibernate::root_incoming;
use crate::message_values::SharedSegment;

use super::*;

pub(crate) unsafe fn export_lists(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    mask: u64,
) -> Result<ListPayload, u32> {
    let mut payload = ListPayload {
        mask,
        ..ListPayload::default()
    };
    let active_mask = if arguments.len() >= 64 {
        mask
    } else {
        mask & ((1u64 << arguments.len()) - 1)
    };
    if active_mask == 0 {
        return Ok(payload);
    }
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context) }.map_err(|_| STATUS_INVALID_ROOT)?;
    let mut typed_entries: Vec<(u8, crate::message_values::TypedValue)> = Vec::new();
    let mut prepaid = None;
    for (index, argument) in arguments.iter_mut().enumerate() {
        if mask & (1u64 << index) == 0 {
            continue;
        }
        let is_map = {
            let heap = ctx.heap();
            heap.heap
                .import_reference(*argument as u64)
                .ok()
                .is_some_and(|r| heap.heap.is_map(r))
        };
        if is_map {
            let exported = super::typed_map::export_typed_map_root_ctx(
                &mut ctx,
                *argument,
                wings_abi::STATUS_SEND_REJECTED,
                &mut prepaid,
            )?;
            typed_entries.push((index as u8, exported));
            *argument = ListPayload::encode(0, 0);
            continue;
        }
        let head_layout = {
            let heap = ctx.heap();
            let reference = heap
                .list_reference(*argument as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if heap
                .heap
                .has_layout(reference, heap.heap.layout_for_index(2))
                .map_err(|_| STATUS_INVALID_ROOT)?
            {
                2u16
            } else {
                1u16
            }
        };
        if head_layout == 2 {
            let exported = super::typed_transfer::export_typed_list_root_ctx(
                &mut ctx,
                *argument,
                wings_abi::STATUS_SEND_REJECTED,
                &mut prepaid,
            )?;
            typed_entries.push((index as u8, exported));
            *argument = ListPayload::encode(0, 0);
            continue;
        }
        if let Some((data, slice_start, slice_len)) = ctx.heap().list_int_slice_shared(*argument)?
            && payload.shared_ints.is_none()
            && slice_len <= crate::message_values::MAX_LIST_ELEMENTS
        {
            let mut rem = slice_len.div_ceil(16);
            while rem > 0 {
                rem -= ctx.checkpoint_batch(rem)?;
            }
            payload.shared_ints = Some(crate::message_values::SharedIntList {
                data,
                start: slice_start as u32,
                len: slice_len as u32,
                arg_index: index as u8,
            });
            *argument = ListPayload::encode(0, slice_len);
            continue;
        }
        let start = payload.values.len;
        let mut current = *argument;
        let mut scratch = [0i64; crate::message_values::MAX_LIST_ELEMENTS];
        let mut scratch_len = 0usize;
        loop {
            ctx.checkpoint(true)?;
            let heap = ctx.heap();
            if let Some(copied) = heap.list_int_slice_copy(current, &mut scratch[scratch_len..])? {
                if start + scratch_len + copied > crate::message_values::MAX_LIST_ELEMENTS {
                    return Err(wings_abi::STATUS_SEND_REJECTED);
                }
                scratch_len += copied;
                break;
            }
            let Some((value, tail)) = heap.list_node(current)? else {
                break;
            };
            if start + scratch_len >= crate::message_values::MAX_LIST_ELEMENTS {
                return Err(wings_abi::STATUS_SEND_REJECTED);
            }
            scratch[scratch_len] = value;
            scratch_len += 1;
            current = tail;
        }
        if payload.shared_ints.is_none()
            && scratch_len >= crate::heap::SHARED_INT_LIST_THRESHOLD
            && mask.count_ones() == 1
        {
            let data = crate::heap::encode_int_slice(&scratch[..scratch_len]);
            #[cfg(feature = "transfer-probe")]
            crate::allocator::record_payload_copy(scratch_len * size_of::<i64>());
            // Promote the sender's own cons-list head slot to `INT_SLICE_LAYOUT`
            // so subsequent fanout sends of the same list value reuse `data`
            // with zero copy and zero allocation!
            let _ = ctx.heap_mut().heap.try_promote_cons_to_int_slice(
                *argument as u64,
                std::sync::Arc::clone(&data),
                scratch_len,
            );
            payload.shared_ints = Some(crate::message_values::SharedIntList {
                data,
                start: 0,
                len: scratch_len as u32,
                arg_index: index as u8,
            });
            *argument = ListPayload::encode(0, scratch_len);
            continue;
        }
        payload
            .values
            .try_extend(&scratch[..scratch_len])
            .map_err(|_| wings_abi::STATUS_SEND_REJECTED)?;
        *argument = ListPayload::encode(start, scratch_len);
        #[cfg(feature = "transfer-probe")]
        crate::allocator::record_payload_copy(scratch_len * size_of::<i64>());
    }
    if !typed_entries.is_empty() {
        let account = ctx.heap().account().clone();
        let typed = crate::message_values::TypedListPayload::from_entries_charged(
            &account,
            typed_entries,
            prepaid,
        )
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        payload.typed = Some(Box::new(typed));
    }
    Ok(payload)
}

#[cfg(test)]
pub(crate) unsafe fn export_bytes(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    mask: u64,
) -> Result<BytePayload, u32> {
    // SAFETY: Caller preconditions match `export_buffers`.
    unsafe { export_buffers(context, arguments, mask, 0) }
}

pub(super) fn message_buffer_meta(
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

pub(super) fn export_heap_buffers(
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
        total_bytes = total_bytes
            .checked_add(slice.len())
            .filter(|&sum| sum <= max_bytes)
            .ok_or(overflow_status)?;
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
            let promoted = ctx
                .heap_mut()
                .share_bytes_for_transfer(reference, is_string)?;
            if let Some(shared) = promoted {
                let mut rem = shared.len().div_ceil(256);
                while rem > 0 {
                    let granted = ctx.checkpoint_batch(rem)?;
                    rem = rem.saturating_sub(granted);
                }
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
            std::sync::Arc::clone(&seg.data),
            seg.char_len,
            max_bytes,
        ) {
            Ok(p) => p,
            Err(_) => {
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
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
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
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        }
    } else {
        let mut p = match BytePayload::new_bounded(&account, mask, inline_length, max_bytes) {
            Ok(p) => p,
            Err(_) => {
                ctx.heap_mut().heap.drop_spare_buffer();
                BytePayload::new_bounded(&account, mask, inline_length, max_bytes)
                    .map_err(|_| STATUS_HEAP_EXHAUSTED)?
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
            let batch_chunks = ctx.checkpoint_batch((len - offset).div_ceil(256))?;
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
        export_buffers_with_limit(
            context,
            arguments,
            bytes_mask,
            string_mask,
            None,
            wings_abi::STATUS_SEND_REJECTED,
        )
    }
}

pub(crate) unsafe fn export_buffers_with_limit(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    bytes_mask: u64,
    string_mask: u64,
    max_bytes_override: Option<usize>,
    overflow_status: u32,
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
    let mut ctx = unsafe { HeapContext::new(context) }.map_err(|_| STATUS_INVALID_ROOT)?;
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

pub(super) fn import_bytes(ctx: &mut HeapContext<'_>, data: &[u8]) -> Result<u64, u32> {
    let mut buffer = ctx.acquire_buffer(data.len())?;
    let mut offset = 0;
    while offset < data.len() {
        let batch_chunks = ctx.checkpoint_batch((data.len() - offset).div_ceil(256))?;
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(data.len());
        buffer.as_mut_vec().extend_from_slice(&data[offset..end]);
        offset = end;
    }
    ctx.commit_buffer(buffer)
}

pub(super) use super::shared_transfer::{
    import_shared_bytes, import_shared_int_slice_ctx, import_validated_string,
};
pub(crate) use super::shared_transfer::{
    import_single_shared_bytes, import_single_shared_int_list,
};

#[cfg(test)]
pub(crate) unsafe fn import_arguments(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(), u32> {
    // SAFETY: Caller preconditions match `import_arguments_typed`.
    unsafe { import_arguments_typed(context, arguments, lists, bytes, None) }
}

pub(crate) unsafe fn import_arguments_typed(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    lists: &ListPayload,
    bytes: &BytePayload,
    param_types: Option<&[(String, wings_abi::ValueType)]>,
) -> Result<(), u32> {
    if (lists.mask | bytes.mask) == 0 && lists.is_empty() && bytes.is_trivially_empty() {
        return if arguments.len() <= 64 {
            Ok(())
        } else {
            Err(STATUS_INVALID_CONTROL)
        };
    }
    let max_bytes = if context.heap_data.is_null() {
        DEFAULT_MESSAGE_BYTES
    } else {
        // SAFETY: Non-null `context.heap_data` points to the active actor's live `AotHeap`.
        unsafe {
            (&*context.heap_data.cast::<AotHeap>())
                .transfer_budget()
                .max_bytes
        }
    };
    if !lists.valid(arguments, lists.mask)
        || !bytes.valid_with_limit(arguments, bytes.mask, max_bytes)
        || lists.mask & bytes.mask != 0
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    if (lists.mask | bytes.mask) == 0 {
        return Ok(());
    }
    if context.heap_data.is_null() {
        return Err(STATUS_HEAP_EXHAUSTED);
    }
    // SAFETY: `context.heap_data` was checked non-null above; caller upholds lifetime/exclusivity.
    let mut ctx = unsafe { HeapContext::new(context)? };
    for (index, argument) in arguments.iter_mut().enumerate() {
        let bit = 1u64 << index;
        if (lists.mask | bytes.mask) & bit == 0 {
            continue;
        }
        ctx.checkpoint(true)?;
        if bytes.mask & bit != 0 {
            let is_string = bytes.string_mask & bit != 0;
            let encoded = if let Some((shared, cached_chars)) = bytes.shared_entry_at(index) {
                import_shared_bytes(
                    &mut ctx,
                    std::sync::Arc::clone(shared),
                    is_string,
                    cached_chars,
                )?
            } else {
                let data = bytes.segment_slice(index, *argument);
                #[cfg(feature = "transfer-probe")]
                crate::allocator::record_payload_copy(data.len());
                if is_string {
                    if (bytes.validated_utf8_mask & bit) != 0 {
                        let cached_chars = bytes.inline_char_len(index);
                        import_validated_string(&mut ctx, data, cached_chars)?
                    } else {
                        ctx.allocate_string_slice(data)?
                    }
                } else {
                    import_bytes(&mut ctx, data)?
                }
            };
            root_incoming(&mut ctx, index, encoded)?;
            *argument = encoded as i64;
            continue;
        }
        if let Some(typed_val) = lists.typed.as_ref().and_then(|t| t.get(index)) {
            let target_ty = param_types
                .and_then(|params| params.get(index))
                .map(|(_, ty)| *ty)
                .ok_or(STATUS_INVALID_CONTROL)?;
            let encoded =
                super::typed_transfer::import_typed_value_ctx(&mut ctx, typed_val, target_ty, 0)?;
            root_incoming(&mut ctx, index, encoded as u64)?;
            *argument = encoded;
            continue;
        }
        if let Some(shared) = lists
            .shared_ints
            .as_ref()
            .filter(|s| usize::from(s.arg_index) == index)
        {
            let encoded = import_shared_int_slice_ctx(
                &mut ctx,
                std::sync::Arc::clone(&shared.data),
                shared.start as usize,
                shared.len as usize,
            )?;
            root_incoming(&mut ctx, index, encoded)?;
            *argument = encoded as i64;
            continue;
        }
        let (start, length) = ListPayload::segment(*argument);
        if length >= crate::heap::SHARED_INT_LIST_THRESHOLD {
            let slice = &lists.values[start..start + length];
            #[cfg(feature = "transfer-probe")]
            crate::allocator::record_payload_copy(length * size_of::<i64>());
            let shared = crate::heap::encode_int_slice(slice);
            let encoded = import_shared_int_slice_ctx(&mut ctx, shared, 0, length)?;
            root_incoming(&mut ctx, index, encoded)?;
            *argument = encoded as i64;
            continue;
        }
        let layout = ctx.heap().heap.layout_for_index(0);
        let mut encoded = ctx.allocate_managed(layout, &[RecordValue::Unit])?;
        root_incoming(&mut ctx, index, encoded)?;
        #[cfg(feature = "transfer-probe")]
        crate::allocator::record_payload_copy(length * size_of::<i64>());
        for value in lists.values[start..start + length].iter().rev() {
            ctx.checkpoint(true)?;
            let (tail, layout) = {
                let heap = ctx.heap();
                let tail = heap
                    .heap
                    .import_reference(encoded)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                (tail, heap.heap.layout_for_index(1))
            };
            encoded =
                ctx.allocate_managed(layout, &[RecordValue::Int(*value), RecordValue::Ref(tail)])?;
            root_incoming(&mut ctx, index, encoded)?;
        }
        *argument = encoded as i64;
    }
    Ok(())
}
