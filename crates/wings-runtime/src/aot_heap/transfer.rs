mod buffers;
#[cfg(test)]
pub(crate) use buffers::export_bytes;
pub(crate) use buffers::{export_buffers, export_buffers_with_stage};
pub(super) use buffers::{export_heap_buffers, message_buffer_meta};

use super::context::HeapContext;
use super::hibernate::root_incoming;
use crate::heap::BYTE_WORK_CHUNK_STEPS;
use crate::message_values::{SharedSegment, TypedListEntry};

use super::*;

#[derive(Clone, Copy)]
pub(crate) enum ExportTarget<'a> {
    Params {
        params: &'a [(String, wings_abi::ValueType)],
        schemas: wings_abi::SchemaSet<'a>,
    },
    Single {
        ty: wings_abi::ValueType,
        schemas: wings_abi::SchemaSet<'a>,
    },
}

impl<'a> ExportTarget<'a> {
    #[inline]
    fn type_at(self, index: usize) -> Option<(wings_abi::ValueType, wings_abi::SchemaSet<'a>)> {
        match self {
            Self::Params { params, schemas } => params.get(index).map(|(_, ty)| (*ty, schemas)),
            Self::Single { ty, schemas } => (index == 0).then_some((ty, schemas)),
        }
    }
}

pub(crate) unsafe fn export_lists(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    mask: u64,
) -> Result<ListPayload, u32> {
    // SAFETY: Caller preconditions match `export_lists_with_target`.
    unsafe { export_lists_with_target(context, arguments, mask, None) }
}

pub(crate) unsafe fn export_lists_with_target(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    mask: u64,
    target: Option<ExportTarget<'_>>,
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
    let mut ctx = unsafe { HeapContext::new(context) }
        .map_err(|_| STATUS_INVALID_ROOT)?
        .with_stage(crate::LimitStage::Send);
    let mut typed_entries: Vec<TypedListEntry> = Vec::new();
    let mut prepaid = None;
    for (index, argument) in arguments.iter_mut().enumerate() {
        if mask & (1u64 << index) == 0 {
            continue;
        }
        let expected = target.and_then(|t| t.type_at(index));
        let is_map = {
            let heap = ctx.heap();
            heap.heap
                .import_reference(*argument as u64)
                .ok()
                .is_some_and(|r| heap.heap.is_map(r))
        };
        if is_map {
            let (exported, stats) = super::typed_map::export_typed_map_root_ctx(
                &mut ctx,
                *argument,
                wings_abi::STATUS_SEND_REJECTED,
                &mut prepaid,
                expected,
            )?;
            typed_entries.push(TypedListEntry {
                arg_index: index as u8,
                value: exported,
                stats,
                origin: None,
            });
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
            let (exported, stats) = super::typed_transfer::export_typed_list_root_ctx(
                &mut ctx,
                *argument,
                wings_abi::STATUS_SEND_REJECTED,
                &mut prepaid,
                expected,
            )?;
            typed_entries.push(TypedListEntry {
                arg_index: index as u8,
                value: exported,
                stats,
                origin: None,
            });
            *argument = ListPayload::encode(0, 0);
            continue;
        }
        if let Some((data, slice_start, slice_len)) = ctx.heap().list_int_slice_shared(*argument)?
            && payload.shared_ints.is_none()
            && slice_len <= crate::message_values::MAX_LIST_ELEMENTS
        {
            let mut rem = slice_len.div_ceil(16);
            while rem > 0 {
                rem -= ctx.checkpoint_batch(rem.min(BYTE_WORK_CHUNK_STEPS))?;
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
                    ctx.record_limit(
                        "export_int_list",
                        crate::LimitKind::MessageNodes,
                        (start + scratch_len + copied) as u64,
                        crate::message_values::MAX_LIST_ELEMENTS as u64,
                        None,
                    );
                    return Err(wings_abi::STATUS_SEND_REJECTED);
                }
                scratch_len += copied;
                break;
            }
            let Some((value, tail)) = heap.list_node(current)? else {
                break;
            };
            if start + scratch_len >= crate::message_values::MAX_LIST_ELEMENTS {
                ctx.record_limit(
                    "export_int_list",
                    crate::LimitKind::MessageNodes,
                    (start + scratch_len + 1) as u64,
                    crate::message_values::MAX_LIST_ELEMENTS as u64,
                    None,
                );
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
                data.clone(),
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
        let typed = crate::message_values::TypedListPayload::from_entries_with_stats(
            &account,
            typed_entries,
            prepaid,
        )
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        payload.typed = Some(Box::new(typed));
    }
    Ok(payload)
}

pub(super) fn import_bytes(ctx: &mut HeapContext<'_>, data: &[u8]) -> Result<u64, u32> {
    let mut buffer = ctx.acquire_buffer(data.len())?;
    let mut offset = 0;
    while offset < data.len() {
        let batch_chunks = ctx.checkpoint_byte_batch(data.len() - offset)?;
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
    let mut ctx = unsafe { HeapContext::new(context)? }.with_stage(crate::LimitStage::Receive);
    for (index, argument) in arguments.iter_mut().enumerate() {
        let bit = 1u64 << index;
        if (lists.mask | bytes.mask) & bit == 0 {
            continue;
        }
        ctx.checkpoint(true)?;
        if bytes.mask & bit != 0 {
            let is_string = bytes.string_mask & bit != 0;
            let encoded = if let Some((shared, cached_chars)) = bytes.shared_entry_at(index) {
                import_shared_bytes(&mut ctx, shared.clone(), is_string, cached_chars)?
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
                shared.data.clone(),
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
