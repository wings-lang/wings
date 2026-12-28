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
    let mut typed_entries: Vec<(u8, crate::message_values::TypedValue)> = Vec::new();
    for (index, argument) in arguments.iter_mut().enumerate() {
        if mask & (1u64 << index) == 0 {
            continue;
        }
        let is_map = {
            let heap = unsafe { context.heap_data.cast::<AotHeap>().as_ref() }
                .ok_or(STATUS_INVALID_ROOT)?;
            heap.heap
                .import_reference(*argument as u64)
                .ok()
                .is_some_and(|r| heap.heap.is_map(r))
        };
        if is_map {
            let exported = unsafe {
                super::typed_map::export_typed_map_root(
                    context,
                    *argument,
                    wings_abi::STATUS_SEND_REJECTED,
                )
            }?;
            typed_entries.push((index as u8, exported));
            *argument = ListPayload::encode(0, 0);
            continue;
        }
        let head_layout = {
            let heap = unsafe { context.heap_data.cast::<AotHeap>().as_ref() }
                .ok_or(STATUS_INVALID_ROOT)?;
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
            let exported = unsafe {
                super::typed_transfer::export_typed_list_root(
                    context,
                    *argument,
                    wings_abi::STATUS_SEND_REJECTED,
                )
            }?;
            typed_entries.push((index as u8, exported));
            *argument = ListPayload::encode(0, 0);
            continue;
        }
        if let Some(shared) = {
            let heap = unsafe { context.heap_data.cast::<AotHeap>().as_ref() }
                .ok_or(STATUS_INVALID_ROOT)?;
            heap.list_int_slice_shared(*argument)?
        } {
            let (data, slice_start, slice_len) = shared;
            if payload.shared_ints.is_none()
                && slice_len <= crate::message_values::MAX_LIST_ELEMENTS
            {
                let mut rem = slice_len.div_ceil(16);
                while rem > 0 {
                    rem -= crate::execution::runtime_checkpoint_batch(context, rem)?;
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
        }
        let start = payload.values.len;
        let mut current = *argument;
        let mut scratch = [0i64; crate::message_values::MAX_LIST_ELEMENTS];
        let mut scratch_len = 0usize;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { context.heap_data.cast::<AotHeap>().as_ref() }
                .ok_or(STATUS_INVALID_ROOT)?;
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
            let _ = unsafe { &mut *context.heap_data.cast::<AotHeap>() }
                .heap
                .try_promote_cons_to_int_slice(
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
        let account = unsafe { context.heap_data.cast::<AotHeap>().as_ref() }
            .ok_or(STATUS_INVALID_ROOT)?
            .account()
            .clone();
        let typed = crate::message_values::TypedListPayload::from_entries(&account, typed_entries)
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

pub(super) unsafe fn export_heap_buffers(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    refs: &[Option<HeapRef>],
    bytes_mask: u64,
    string_mask: u64,
    overflow_status: u32,
) -> Result<BytePayload, u32> {
    let mask = bytes_mask | string_mask;
    if mask == 0 {
        return Ok(BytePayload::default());
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut lengths = [0usize; 64];
    let mut char_lens = [None; 64];
    let mut total_bytes = 0usize;

    for (index, slot_ref) in refs.iter().enumerate() {
        if (mask & (1u64 << index)) == 0 {
            continue;
        }
        crate::execution::runtime_checkpoint(context, true)?;
        let reference = slot_ref.ok_or(STATUS_INVALID_ROOT)?;
        let is_string = (string_mask & (1u64 << index)) != 0;
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
        let (slice, chars) = message_buffer_meta(heap, reference, is_string)?;
        total_bytes = total_bytes
            .checked_add(slice.len())
            .filter(|&sum| sum <= MAX_MESSAGE_BYTES)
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
            let promoted = unsafe { pointer.as_mut() }
                .ok_or(STATUS_INVALID_ROOT)?
                .share_bytes_for_transfer(reference, is_string)?;
            if let Some(shared) = promoted {
                let mut rem = shared.len().div_ceil(256);
                while rem > 0 {
                    let granted = crate::execution::runtime_checkpoint_batch(context, rem)?;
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

    let account = unsafe { &*pointer }.account().clone();
    if let Some(seg) = single {
        let shared_len = seg.data.len();
        let payload = match BytePayload::from_shared_with_meta(
            &account,
            mask,
            string_mask,
            shared_mask,
            std::sync::Arc::clone(&seg.data),
            seg.char_len,
        ) {
            Ok(p) => p,
            Err(_) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::from_shared_with_meta(
                    &account,
                    mask,
                    string_mask,
                    shared_mask,
                    seg.data,
                    seg.char_len,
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
        match BytePayload::try_from_mixed_segments(
            &account,
            mask,
            string_mask,
            shared_mask,
            inline_length,
            boxed,
        ) {
            Ok(p) => p,
            Err((_, boxed)) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::from_mixed_segments(
                    &account,
                    mask,
                    string_mask,
                    shared_mask,
                    inline_length,
                    boxed,
                )
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
            }
        }
    } else {
        let mut p = match BytePayload::new(&account, mask, inline_length) {
            Ok(p) => p,
            Err(_) => {
                unsafe { &mut *pointer }.heap.drop_spare_buffer();
                BytePayload::new(&account, mask, inline_length)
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
            let batch_chunks =
                crate::execution::runtime_checkpoint_batch(context, (len - offset).div_ceil(256))?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(len);
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
            let (bytes, _) = message_buffer_meta(heap, reference, is_string)?;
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
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut refs = [None; 64];
    {
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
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
    unsafe {
        export_heap_buffers(
            context,
            arguments,
            &refs[..arguments.len()],
            bytes_mask,
            string_mask,
            wings_abi::STATUS_SEND_REJECTED,
        )
    }
}

pub(super) unsafe fn import_bytes(context: &mut ScalarContext, data: &[u8]) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { ops::acquire_managed_buffer(context, data.len()) }?;
    let mut offset = 0;
    while offset < data.len() {
        let batch_chunks = crate::execution::runtime_checkpoint_batch(
            context,
            (data.len() - offset).div_ceil(256),
        )?;
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(data.len());
        buffer.as_mut_vec().extend_from_slice(&data[offset..end]);
        offset = end;
    }
    let mut buffer = Some(buffer);
    let mut gc = GcEscalation::None;
    loop {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { &mut *pointer }
                .heap
                .allocate_bytes_chunk(&mut buffer, &mut cursor)
            {
                Ok(Some(reference)) => return Ok(reference.encoded()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if !unsafe { collect_for_retry(context, &mut gc) }? {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
    }
}

pub(super) use super::shared_transfer::{
    import_shared_bytes, import_shared_int_slice, import_validated_string,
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
    if !lists.valid(arguments, lists.mask)
        || !bytes.valid(arguments, bytes.mask)
        || lists.mask & bytes.mask != 0
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    for (index, argument) in arguments.iter_mut().enumerate() {
        let bit = 1u64 << index;
        if (lists.mask | bytes.mask) & bit == 0 {
            continue;
        }
        if context.heap_data.is_null() {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
        crate::execution::runtime_checkpoint(context, true)?;
        if bytes.mask & bit != 0 {
            let is_string = bytes.string_mask & bit != 0;
            let encoded = if let Some((shared, cached_chars)) = bytes.shared_entry_at(index) {
                unsafe {
                    import_shared_bytes(
                        context,
                        std::sync::Arc::clone(shared),
                        is_string,
                        cached_chars,
                    )
                }?
            } else {
                let data = bytes.segment_slice(index, *argument);
                #[cfg(feature = "transfer-probe")]
                crate::allocator::record_payload_copy(data.len());
                if is_string {
                    if (bytes.validated_utf8_mask & bit) != 0 {
                        let cached_chars = bytes.inline_char_len(index);
                        unsafe { import_validated_string(context, data, cached_chars) }?
                    } else {
                        unsafe {
                            string_literal(
                                context,
                                [data.as_ptr() as usize as i64, data.len() as i64, 0],
                            )
                        }?
                    }
                } else {
                    unsafe { import_bytes(context, data) }?
                }
            };
            unsafe { root_incoming(context, index, encoded) }?;
            *argument = encoded as i64;
            continue;
        }
        if let Some(typed_val) = lists.typed.as_ref().and_then(|t| t.get(index)) {
            let target_ty = param_types
                .and_then(|params| params.get(index))
                .map(|(_, ty)| *ty)
                .ok_or(STATUS_INVALID_CONTROL)?;
            let encoded = unsafe {
                super::typed_transfer::import_typed_value(context, typed_val, target_ty, 0)
            }?;
            unsafe { root_incoming(context, index, encoded as u64) }?;
            *argument = encoded;
            continue;
        }
        if let Some(shared) = lists
            .shared_ints
            .as_ref()
            .filter(|s| usize::from(s.arg_index) == index)
        {
            let encoded = unsafe {
                import_shared_int_slice(
                    context,
                    std::sync::Arc::clone(&shared.data),
                    shared.start as usize,
                    shared.len as usize,
                )
            }?;
            unsafe { root_incoming(context, index, encoded) }?;
            *argument = encoded as i64;
            continue;
        }
        let (start, length) = ListPayload::segment(*argument);
        if length >= crate::heap::SHARED_INT_LIST_THRESHOLD {
            let slice = &lists.values[start..start + length];
            #[cfg(feature = "transfer-probe")]
            crate::allocator::record_payload_copy(length * size_of::<i64>());
            let shared = crate::heap::encode_int_slice(slice);
            let encoded = unsafe { import_shared_int_slice(context, shared, 0, length) }?;
            unsafe { root_incoming(context, index, encoded) }?;
            *argument = encoded as i64;
            continue;
        }
        let layout = unsafe { &*context.heap_data.cast::<AotHeap>() }
            .heap
            .layout_for_index(0);
        let mut encoded = unsafe { allocate_managed(context, layout, &[RecordValue::Unit]) }?;
        unsafe { root_incoming(context, index, encoded) }?;
        #[cfg(feature = "transfer-probe")]
        crate::allocator::record_payload_copy(length * size_of::<i64>());
        for value in lists.values[start..start + length].iter().rev() {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { &*context.heap_data.cast::<AotHeap>() };
            let tail = heap
                .heap
                .import_reference(encoded)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let layout = heap.heap.layout_for_index(1);
            encoded = unsafe {
                allocate_managed(
                    context,
                    layout,
                    &[RecordValue::Int(*value), RecordValue::Ref(tail)],
                )
            }?;
            unsafe { root_incoming(context, index, encoded) }?;
        }
        *argument = encoded as i64;
    }
    Ok(())
}
