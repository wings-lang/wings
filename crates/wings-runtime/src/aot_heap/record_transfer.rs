use super::context::HeapContext;
use super::*;

pub(crate) unsafe fn export_record_reply(
    context: &mut ScalarContext,
    encoded: i64,
    root: u16,
    schemas: Arc<wings_abi::TypeSchemas>,
) -> Result<RecordReply, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context) }
        .map_err(|_| STATUS_INVALID_ROOT)?
        .with_stage(crate::LimitStage::Send);
    let account = {
        let heap = ctx.heap();
        heap.typed_reference(wings_abi::ValueType::RecordRef(root), encoded)?;
        heap.account().clone()
    };
    let lease = match RecordReply::reserve_shared(&account, root, Arc::clone(&schemas)) {
        Ok(lease) => lease,
        Err(STATUS_HEAP_EXHAUSTED) => {
            ctx.drain_deferred_maps()?;
            ctx.heap_mut().heap.drop_spare_buffer();
            RecordReply::reserve_shared(&account, root, Arc::clone(&schemas))?
        }
        Err(err) => return Err(err),
    };
    let expansion = wings_abi::expand_record_schema(&schemas.records, root)
        .map_err(|_| STATUS_REPLY_REJECTED)?;
    let mut arguments = [0; 64];
    let mut references = [0; 64];
    let mut lists = ListPayload::default();
    let mut count = 0;
    collect_record_fields(
        &mut ctx,
        encoded,
        root,
        &schemas.records,
        &mut arguments,
        &mut references,
        &mut count,
    )?;
    if count != expansion.count {
        return Err(STATUS_INVALID_ROOT);
    }

    let schema_set = wings_abi::SchemaSet::new(&schemas.records, &schemas.lists, &schemas.maps);
    let mut typed_entries: Vec<crate::message_values::TypedListEntry> = Vec::new();
    let mut prepaid = None;
    for (index, ty) in expansion.fields[..count].iter().enumerate() {
        if !ty.uses_list_payload() {
            continue;
        }
        lists.mask |= 1u64 << index;
        if ty.is_map() {
            let (exported, stats) = super::typed_map::export_typed_map_root_ctx(
                &mut ctx,
                references[index] as i64,
                STATUS_REPLY_REJECTED,
                &mut prepaid,
                Some((*ty, schema_set)),
            )?;
            typed_entries.push(crate::message_values::TypedListEntry {
                arg_index: index as u8,
                value: exported,
                stats,
                origin: None,
            });
            arguments[index] = ListPayload::encode(0, 0);
            continue;
        }
        let is_ref_cons = {
            let heap = ctx.heap();
            let reference = heap
                .list_reference(references[index])
                .map_err(|_| STATUS_INVALID_ROOT)?;
            heap.heap
                .has_layout(reference, heap.heap.layout_for_index(2))
                .map_err(|_| STATUS_INVALID_ROOT)?
        };
        if is_ref_cons {
            let (exported, stats) = super::typed_transfer::export_typed_list_root_ctx(
                &mut ctx,
                references[index] as i64,
                STATUS_REPLY_REJECTED,
                &mut prepaid,
                Some((*ty, schema_set)),
            )?;
            typed_entries.push(crate::message_values::TypedListEntry {
                arg_index: index as u8,
                value: exported,
                stats,
                origin: None,
            });
            arguments[index] = ListPayload::encode(0, 0);
            continue;
        }
        let start = lists.len();
        let mut current = references[index] as i64;
        let mut scratch = [0i64; crate::message_values::MAX_LIST_ELEMENTS];
        let mut scratch_len = 0usize;
        loop {
            ctx.checkpoint(true)?;
            let heap = ctx.heap();
            if let Some(copied) = heap
                .list_int_slice_copy(current, &mut scratch[scratch_len..])
                .map_err(|_| STATUS_REPLY_REJECTED)?
            {
                if start + scratch_len + copied > crate::message_values::MAX_LIST_ELEMENTS {
                    return Err(STATUS_REPLY_REJECTED);
                }
                scratch_len += copied;
                break;
            }
            let Some((value, tail)) = heap.list_node(current)? else {
                break;
            };
            if start + scratch_len >= crate::message_values::MAX_LIST_ELEMENTS {
                return Err(STATUS_REPLY_REJECTED);
            }
            scratch[scratch_len] = value;
            scratch_len += 1;
            current = tail;
        }
        lists
            .values
            .try_extend(&scratch[..scratch_len])
            .map_err(|_| STATUS_REPLY_REJECTED)?;
        arguments[index] = ListPayload::encode(start, scratch_len);
    }
    if !typed_entries.is_empty() {
        let typed = crate::message_values::TypedListPayload::from_entries_with_stats(
            &account,
            typed_entries,
            prepaid,
        )
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        lists.typed = Some(Box::new(typed));
    }

    let mut bytes_mask = 0;
    let mut string_mask = 0;
    let mut refs = [None; 64];
    for (index, ty) in expansion.fields[..count].iter().enumerate() {
        if !matches!(
            ty,
            wings_abi::ValueType::BytesRef
                | wings_abi::ValueType::StringRef
                | wings_abi::ValueType::JsonRef
        ) {
            continue;
        }
        let reference = ctx.heap().typed_reference(*ty, references[index] as i64)?;
        refs[index] = Some(reference);
        if matches!(
            ty,
            wings_abi::ValueType::StringRef | wings_abi::ValueType::JsonRef
        ) {
            string_mask |= 1u64 << index;
        } else {
            bytes_mask |= 1u64 << index;
        }
    }
    let max_bytes = ctx.heap().transfer_budget().max_bytes;
    let bytes = super::transfer::export_heap_buffers(
        &mut ctx,
        &mut arguments[..count],
        &refs[..count],
        bytes_mask,
        string_mask,
        max_bytes,
        STATUS_REPLY_REJECTED,
    )?;
    let payload = crate::host::values::HostMessage {
        arguments,
        count,
        lists,
        bytes,
    };
    RecordReply::from_parts_bounded(lease, payload, max_bytes).map_err(|_| STATUS_INVALID_ROOT)
}

fn collect_record_fields(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    schema: u16,
    records: &[wings_abi::RecordSchema],
    arguments: &mut [i64; 64],
    references: &mut [u64; 64],
    count: &mut usize,
) -> Result<(), u32> {
    ctx.checkpoint(true)?;
    let record = records
        .get(usize::from(schema))
        .ok_or(STATUS_INVALID_ROOT)?;
    let reference = {
        let heap = ctx.heap();
        let reference = heap.typed_reference(wings_abi::ValueType::RecordRef(schema), encoded)?;
        heap.named_layouts()
            .get(usize::from(schema))
            .filter(|layout| layout.count == record.fields.len())
            .ok_or(STATUS_INVALID_ROOT)?;
        reference
    };
    for (field_index, (_, ty)) in record.fields.iter().enumerate() {
        ctx.checkpoint(true)?;
        let value = ctx
            .heap()
            .heap
            .get(reference, field_index)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if let wings_abi::ValueType::RecordRef(nested) = ty {
            let RecordValue::Ref(nested_value) = value else {
                return Err(STATUS_INVALID_ROOT);
            };
            collect_record_fields(
                ctx,
                nested_value.encoded() as i64,
                *nested,
                records,
                arguments,
                references,
                count,
            )?;
            continue;
        }
        if *count == wings_abi::MAX_RECORD_REPLY_NODES {
            return Err(STATUS_REPLY_REJECTED);
        }
        let index = *count;
        match (*ty, value) {
            (wings_abi::ValueType::Int | wings_abi::ValueType::Float, RecordValue::Int(value)) => {
                arguments[index] = value
            }
            (wings_abi::ValueType::Pid, RecordValue::Int(value)) if value >= 0 => {
                arguments[index] = value
            }
            (wings_abi::ValueType::Bool, RecordValue::Bool(value)) => {
                arguments[index] = i64::from(value)
            }
            (wings_abi::ValueType::Unit, RecordValue::Unit) => arguments[index] = 0,
            (
                ty @ (wings_abi::ValueType::ListRef(_)
                | wings_abi::ValueType::MapRef(_)
                | wings_abi::ValueType::BytesRef
                | wings_abi::ValueType::StringRef
                | wings_abi::ValueType::JsonRef),
                RecordValue::Ref(value),
            ) => {
                ctx.heap().typed_reference(ty, value.encoded() as i64)?;
                references[index] = value.encoded();
            }
            _ => return Err(STATUS_INVALID_ROOT),
        }
        *count += 1;
    }
    Ok(())
}
