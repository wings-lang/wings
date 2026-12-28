use super::*;

pub(crate) unsafe fn export_record_reply(
    context: &mut ScalarContext,
    encoded: i64,
    root: u16,
    records: Arc<[wings_abi::RecordSchema]>,
) -> Result<RecordReply, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
    heap.typed_reference(wings_abi::ValueType::RecordRef(root), encoded)?;
    let account = heap.account().clone();
    let lease = match RecordReply::reserve_shared(&account, root, Arc::clone(&records)) {
        Ok(lease) => lease,
        Err(STATUS_HEAP_EXHAUSTED) => {
            unsafe { &mut *pointer }.heap.drop_spare_buffer();
            RecordReply::reserve_shared(&account, root, Arc::clone(&records))?
        }
        Err(err) => return Err(err),
    };
    let expansion =
        wings_abi::expand_record_schema(&records, root).map_err(|_| STATUS_REPLY_REJECTED)?;
    let mut arguments = [0; 64];
    let mut references = [0; 64];
    let mut lists = ListPayload::default();
    let mut count = 0;
    collect_record_fields(
        context,
        encoded,
        root,
        &records,
        &mut arguments,
        &mut references,
        &mut count,
    )?;
    if count != expansion.count {
        return Err(STATUS_INVALID_ROOT);
    }

    let mut typed_entries: Vec<(u8, crate::message_values::TypedValue)> = Vec::new();
    for (index, ty) in expansion.fields[..count].iter().enumerate() {
        if !ty.uses_list_payload() {
            continue;
        }
        lists.mask |= 1u64 << index;
        if ty.is_map() {
            let exported = unsafe {
                super::typed_map::export_typed_map_root(
                    context,
                    references[index] as i64,
                    STATUS_REPLY_REJECTED,
                )
            }?;
            typed_entries.push((index as u8, exported));
            arguments[index] = ListPayload::encode(0, 0);
            continue;
        }
        let is_ref_cons = {
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
            let reference = heap
                .list_reference(references[index])
                .map_err(|_| STATUS_INVALID_ROOT)?;
            heap.heap
                .has_layout(reference, heap.heap.layout_for_index(2))
                .map_err(|_| STATUS_INVALID_ROOT)?
        };
        if is_ref_cons {
            let exported = unsafe {
                super::typed_transfer::export_typed_list_root(
                    context,
                    references[index] as i64,
                    STATUS_REPLY_REJECTED,
                )
            }?;
            typed_entries.push((index as u8, exported));
            arguments[index] = ListPayload::encode(0, 0);
            continue;
        }
        let start = lists.len();
        let mut current = references[index] as i64;
        let mut scratch = [0i64; crate::message_values::MAX_LIST_ELEMENTS];
        let mut scratch_len = 0usize;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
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
        let typed = crate::message_values::TypedListPayload::from_entries(&account, typed_entries)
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
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
        let reference = heap.typed_reference(*ty, references[index] as i64)?;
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
    let bytes = unsafe {
        super::transfer::export_heap_buffers(
            context,
            &mut arguments[..count],
            &refs[..count],
            bytes_mask,
            string_mask,
            STATUS_REPLY_REJECTED,
        )
    }?;
    let payload = crate::host::values::HostMessage {
        arguments,
        count,
        lists,
        bytes,
    };
    RecordReply::from_parts(lease, payload).map_err(|_| STATUS_INVALID_ROOT)
}

fn collect_record_fields(
    context: &mut ScalarContext,
    encoded: i64,
    schema: u16,
    records: &[wings_abi::RecordSchema],
    arguments: &mut [i64; 64],
    references: &mut [u64; 64],
    count: &mut usize,
) -> Result<(), u32> {
    crate::execution::runtime_checkpoint(context, true)?;
    let pointer = context.heap_data.cast::<AotHeap>();
    // SAFETY: Caller passes a live `ScalarContext` whose `heap_data` points to `AotHeap`.
    let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
    let reference = heap.typed_reference(wings_abi::ValueType::RecordRef(schema), encoded)?;
    let record = records
        .get(usize::from(schema))
        .ok_or(STATUS_INVALID_ROOT)?;
    heap.named_layouts()
        .get(usize::from(schema))
        .filter(|layout| layout.count == record.fields.len())
        .ok_or(STATUS_INVALID_ROOT)?;
    for (field_index, (_, ty)) in record.fields.iter().enumerate() {
        crate::execution::runtime_checkpoint(context, true)?;
        // SAFETY: Re-established after `runtime_checkpoint` returns; `heap_data` stays valid.
        let value = unsafe { pointer.as_ref() }
            .ok_or(STATUS_INVALID_ROOT)?
            .heap
            .get(reference, field_index)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if let wings_abi::ValueType::RecordRef(nested) = ty {
            let RecordValue::Ref(nested_value) = value else {
                return Err(STATUS_INVALID_ROOT);
            };
            collect_record_fields(
                context,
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
                ty @ (wings_abi::ValueType::ListRef
                | wings_abi::ValueType::TypedListRef(_)
                | wings_abi::ValueType::MapRef(_)
                | wings_abi::ValueType::BytesRef
                | wings_abi::ValueType::StringRef
                | wings_abi::ValueType::JsonRef),
                RecordValue::Ref(value),
            ) => {
                unsafe { pointer.as_ref() }
                    .ok_or(STATUS_INVALID_ROOT)?
                    .typed_reference(ty, value.encoded() as i64)?;
                references[index] = value.encoded();
            }
            _ => return Err(STATUS_INVALID_ROOT),
        }
        *count += 1;
    }
    Ok(())
}
