use wings_abi::{
    MAX_LIST_DEPTH, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT, ScalarContext, ValueType,
};

use crate::Reservation;
use crate::heap::RecordValue;
use crate::message_values::{SharedIntSlice, TypedBuffer, TypedValue};

use super::context::HeapContext;
use super::transfer;

#[cfg(test)]
pub(crate) unsafe fn export_typed_list_root(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    unsafe { export_typed_list_root_charged(context, encoded, overflow_status) }.map(|(v, _)| v)
}

pub(crate) unsafe fn export_typed_list_root_charged(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
) -> Result<(TypedValue, Option<Reservation>), u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context) }.map_err(|_| STATUS_INVALID_ROOT)?;
    let mut prepaid = None;
    let value = export_typed_list_root_ctx(&mut ctx, encoded, overflow_status, &mut prepaid)?;
    Ok((value, prepaid))
}

pub(super) fn export_typed_list_root_ctx(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
) -> Result<TypedValue, u32> {
    let mut nodes = 0usize;
    let mut total_bytes = 0usize;
    export_list_value(
        ctx,
        encoded,
        0,
        &mut nodes,
        &mut total_bytes,
        overflow_status,
        prepaid,
    )
}

fn export_list_value(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    depth: usize,
    nodes: &mut usize,
    total_bytes: &mut usize,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(overflow_status);
    }
    let budget = ctx.heap().transfer_budget();
    *nodes = nodes.saturating_add(1);
    if *nodes > budget.max_nodes {
        return Err(overflow_status);
    }
    let head_layout = {
        let heap = ctx.heap();
        let reference = heap
            .list_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if heap
            .heap
            .has_layout(reference, heap.heap.layout_for_index(0))
            .map_err(|_| STATUS_INVALID_ROOT)?
        {
            return Ok(TypedValue::IntList(Vec::new()));
        }
        if heap
            .heap
            .has_layout(reference, heap.heap.layout_for_index(1))
            .map_err(|_| STATUS_INVALID_ROOT)?
            || heap
                .heap
                .int_slice_view(reference)
                .map_err(|_| STATUS_INVALID_ROOT)?
                .is_some()
        {
            1u16
        } else {
            2u16
        }
    };
    if head_layout == 1 {
        if let Some((data, slice_start, slice_len)) = ctx.heap().list_int_slice_shared(encoded)? {
            return super::shared_transfer::export_typed_shared_int_slice(
                ctx,
                data,
                slice_start,
                slice_len,
                nodes,
                total_bytes,
                overflow_status,
            );
        }
        let mut values = Vec::new();
        let mut current = encoded;
        loop {
            ctx.checkpoint(true)?;
            let heap = ctx.heap();
            let cur_ref = heap
                .heap
                .import_reference(current as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if let Some((bytes, start, len)) = heap
                .heap
                .int_slice_view(cur_ref)
                .map_err(|_| STATUS_INVALID_ROOT)?
            {
                *nodes = nodes.saturating_add(len);
                *total_bytes = total_bytes.saturating_add(len.saturating_mul(8));
                if *nodes > budget.max_nodes || *total_bytes > budget.max_bytes {
                    return Err(overflow_status);
                }
                values.try_reserve(len).map_err(|_| STATUS_HEAP_EXHAUSTED)?;
                for i in 0..len {
                    values.push(crate::heap::decode_int_slice_at(bytes, start + i));
                }
                break;
            }
            let Some((value, tail)) = heap.list_node(current)? else {
                break;
            };
            *nodes = nodes.saturating_add(1);
            *total_bytes = total_bytes.saturating_add(8);
            if *nodes > budget.max_nodes || *total_bytes > budget.max_bytes {
                return Err(overflow_status);
            }
            values.try_reserve(1).map_err(|_| STATUS_HEAP_EXHAUSTED)?;
            values.push(value);
            current = tail;
        }
        #[cfg(feature = "transfer-probe")]
        if !values.is_empty() {
            crate::allocator::record_payload_copy(values.len() * std::mem::size_of::<i64>());
        }
        if values.len() >= crate::heap::SHARED_INT_LIST_THRESHOLD {
            let data = crate::heap::encode_int_slice(&values);
            let _ = ctx.heap_mut().heap.try_promote_cons_to_int_slice(
                encoded as u64,
                std::sync::Arc::clone(&data),
                values.len(),
            );
            return Ok(TypedValue::SharedIntList(SharedIntSlice {
                data,
                start: 0,
                len: values.len() as u32,
            }));
        }
        return Ok(TypedValue::IntList(values));
    }
    let mut items = Vec::new();
    let mut current = encoded;
    loop {
        ctx.checkpoint(true)?;
        let (head_ref, tail) = {
            let heap = ctx.heap();
            let reference = heap
                .list_reference(current as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if heap
                .heap
                .has_layout(reference, heap.heap.layout_for_index(0))
                .map_err(|_| STATUS_INVALID_ROOT)?
            {
                break;
            }
            let RecordValue::Ref(head_ref) = heap
                .heap
                .get(reference, 0)
                .map_err(|_| STATUS_INVALID_ROOT)?
            else {
                return Err(STATUS_INVALID_ROOT);
            };
            let RecordValue::Ref(tail_ref) = heap
                .heap
                .get(reference, 1)
                .map_err(|_| STATUS_INVALID_ROOT)?
            else {
                return Err(STATUS_INVALID_ROOT);
            };
            (head_ref, tail_ref.encoded() as i64)
        };
        let exported = export_ref_value(
            ctx,
            head_ref.encoded() as i64,
            depth + 1,
            nodes,
            total_bytes,
            overflow_status,
            prepaid,
        )?;
        items.try_reserve(1).map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        items.push(exported);
        current = tail;
    }
    Ok(TypedValue::List(items))
}

pub(super) fn export_ref_value(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    depth: usize,
    nodes: &mut usize,
    total_bytes: &mut usize,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(overflow_status);
    }
    ctx.checkpoint(true)?;
    let budget = ctx.heap().transfer_budget();
    let (reference, buffer) = {
        let heap = ctx.heap();
        let reference = heap
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let buffer = heap
            .heap
            .string_view(reference)
            .map(|(data, chars)| (data.len(), Some(chars as u32)))
            .or_else(|_| heap.heap.bytes(reference).map(|data| (data.len(), None)));
        (reference, buffer)
    };
    if let Ok((len, chars)) = buffer {
        *nodes = nodes.saturating_add(1);
        *total_bytes = total_bytes.saturating_add(len);
        if *nodes > budget.max_nodes || *total_bytes > budget.max_bytes {
            return Err(overflow_status);
        }
        let is_string = chars.is_some();
        if len >= crate::heap::SHARED_BYTES_THRESHOLD
            && let Some(shared) = ctx
                .heap_mut()
                .share_bytes_for_transfer(reference, is_string)?
        {
            let mut chunks = len.div_ceil(256);
            while chunks > 0 {
                chunks -= ctx.checkpoint_batch(chunks)?;
            }
            return Ok(TypedValue::Buffer(TypedBuffer::Shared(shared, chars)));
        }
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(len)
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        for offset in (0..len).step_by(256) {
            if offset != 0 {
                ctx.checkpoint(true)?;
            }
            let (data, _) = transfer::message_buffer_meta(ctx.heap(), reference, is_string)?;
            owned.extend_from_slice(&data[offset..(offset + 256).min(len)]);
        }
        return Ok(TypedValue::Buffer(if is_string {
            TypedBuffer::String(
                String::from_utf8(owned).map_err(|_| wings_abi::STATUS_INVALID_STRING)?,
            )
        } else {
            TypedBuffer::Bytes(owned)
        }));
    }
    if ctx.heap().heap.is_map(reference) {
        return super::typed_map::export_map_value(
            ctx,
            encoded,
            depth,
            nodes,
            total_bytes,
            overflow_status,
            prepaid,
        );
    }
    if ctx.heap().list_reference(encoded as u64).is_ok() {
        return export_list_value(
            ctx,
            encoded,
            depth,
            nodes,
            total_bytes,
            overflow_status,
            prepaid,
        );
    }
    let named = {
        let heap = ctx.heap();
        let named_idx = heap
            .named_layouts()
            .iter()
            .position(|layout| {
                heap.heap
                    .has_layout(reference, heap.heap.layout_for_index(layout.layout_index))
                    .unwrap_or(false)
            })
            .ok_or(STATUS_INVALID_ROOT)?;
        heap.named_layouts()[named_idx]
    };
    *nodes = nodes.saturating_add(1);
    if *nodes > budget.max_nodes {
        return Err(overflow_status);
    }
    let mut fields = Vec::new();
    fields
        .try_reserve_exact(named.count)
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
    for (field_idx, &field_ty) in named.types.iter().enumerate().take(named.count) {
        ctx.checkpoint(true)?;
        let raw = ctx
            .heap()
            .heap
            .get(reference, field_idx)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let val = match (field_ty, raw) {
            (ValueType::Int | ValueType::Float, RecordValue::Int(v)) => TypedValue::Int(v),
            (ValueType::Bool, RecordValue::Bool(v)) => TypedValue::Bool(v),
            (ValueType::Unit, RecordValue::Unit) => TypedValue::Unit,
            (ValueType::Pid, RecordValue::Int(v)) if v >= 0 => TypedValue::Pid(v),
            (ty, RecordValue::Ref(r)) if ty.is_reference() => export_ref_value(
                ctx,
                r.encoded() as i64,
                depth + 1,
                nodes,
                total_bytes,
                overflow_status,
                prepaid,
            )?,
            _ => return Err(STATUS_INVALID_ROOT),
        };
        fields.push(val);
    }
    Ok(TypedValue::Record(fields))
}

#[cfg(test)]
pub(super) unsafe fn import_typed_value(
    context: &mut ScalarContext,
    value: &TypedValue,
    ty: ValueType,
    depth: usize,
) -> Result<i64, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context)? };
    import_typed_value_ctx(&mut ctx, value, ty, depth)
}

pub(super) fn import_typed_value_ctx(
    ctx: &mut HeapContext<'_>,
    value: &TypedValue,
    ty: ValueType,
    depth: usize,
) -> Result<i64, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    ctx.checkpoint(true)?;
    match (ty, value) {
        (ValueType::Int | ValueType::Float, TypedValue::Int(v)) => Ok(*v),
        (ValueType::Bool, TypedValue::Bool(v)) => Ok(i64::from(*v)),
        (ValueType::Bool, TypedValue::Int(v)) if matches!(*v, 0 | 1) => Ok(*v),
        (ValueType::Unit, TypedValue::Unit) => Ok(0),
        (ValueType::Unit, TypedValue::Int(0)) => Ok(0),
        (ValueType::Pid, TypedValue::Pid(v)) | (ValueType::Pid, TypedValue::Int(v)) if *v >= 0 => {
            Ok(*v)
        }
        (ValueType::BytesRef, TypedValue::Buffer(TypedBuffer::Bytes(data))) => {
            let encoded = transfer::import_bytes(ctx, data)?;
            Ok(encoded as i64)
        }
        (ValueType::StringRef, TypedValue::Buffer(TypedBuffer::String(text))) => {
            let encoded = transfer::import_validated_string(ctx, text.as_bytes(), None)?;
            Ok(encoded as i64)
        }
        (
            ValueType::BytesRef | ValueType::StringRef | ValueType::JsonRef,
            TypedValue::Buffer(TypedBuffer::Shared(data, chars)),
        ) if chars.is_some() == matches!(ty, ValueType::StringRef | ValueType::JsonRef) => {
            let encoded = transfer::import_shared_bytes(
                ctx,
                data.clone(),
                chars.is_some(),
                chars.map(|count| count as usize),
            )?;
            Ok(encoded as i64)
        }
        (ValueType::ListRef(idx), TypedValue::IntList(vals)) => {
            let elem_ty = ctx
                .heap()
                .list_schemas()
                .get(usize::from(idx))
                .copied()
                .ok_or(STATUS_INVALID_ROOT)?;
            if elem_ty.is_reference() {
                if vals.is_empty() {
                    let layout = ctx.heap().heap.layout_for_index(0);
                    let encoded = ctx.allocate_managed(layout, &[RecordValue::Unit])?;
                    return Ok(encoded as i64);
                }
                return Err(wings_abi::STATUS_INVALID_CONTROL);
            }
            import_scalar_list(ctx, vals)
        }
        (ValueType::ListRef(idx), TypedValue::SharedIntList(slice)) => {
            let elem_ty = ctx
                .heap()
                .list_schemas()
                .get(usize::from(idx))
                .copied()
                .ok_or(STATUS_INVALID_ROOT)?;
            if elem_ty.is_reference() {
                if slice.is_empty() {
                    let layout = ctx.heap().heap.layout_for_index(0);
                    let encoded = ctx.allocate_managed(layout, &[RecordValue::Unit])?;
                    return Ok(encoded as i64);
                }
                return Err(wings_abi::STATUS_INVALID_CONTROL);
            }
            super::shared_transfer::import_shared_scalar_list(ctx, slice)
        }
        (ValueType::ListRef(idx), TypedValue::List(items)) => {
            let elem_ty = ctx
                .heap()
                .list_schemas()
                .get(usize::from(idx))
                .copied()
                .ok_or(STATUS_INVALID_ROOT)?;
            import_ref_or_scalar_list(ctx, items, elem_ty, depth)
        }
        (ValueType::RecordRef(schema), TypedValue::Record(fields)) => {
            let (layout, field_types, count) = {
                let heap = ctx.heap();
                let named = heap
                    .named_layouts()
                    .get(usize::from(schema))
                    .ok_or(STATUS_INVALID_ROOT)?;
                let layout = heap.heap.layout_for_index(named.layout_index);
                (layout, named.types, named.count)
            };
            if fields.len() != count {
                return Err(wings_abi::STATUS_INVALID_CONTROL);
            }
            ctx.with_dynamic_roots([0u64; wings_abi::MAX_RECORD_FIELDS], 0, |ctx, roots| {
                let mut root_count = 0usize;
                let mut raw_values = [RecordValue::Unit; wings_abi::MAX_RECORD_FIELDS];
                for i in 0..count {
                    let fty = field_types[i];
                    let raw = import_typed_value_ctx(ctx, &fields[i], fty, depth + 1)?;
                    if fty.is_reference() {
                        roots.set(root_count, raw as u64);
                        root_count += 1;
                        roots.set_count(root_count);
                        let r = ctx
                            .heap()
                            .heap
                            .import_reference(raw as u64)
                            .map_err(|_| STATUS_INVALID_ROOT)?;
                        raw_values[i] = RecordValue::Ref(r);
                    } else {
                        raw_values[i] = match fty {
                            ValueType::Bool => RecordValue::Bool(raw != 0),
                            ValueType::Unit => RecordValue::Unit,
                            _ => RecordValue::Int(raw),
                        };
                    }
                }
                let encoded = ctx.allocate_managed(layout, &raw_values[..count])?;
                Ok(encoded as i64)
            })
        }
        (ValueType::MapRef(idx), TypedValue::Map(entries)) => {
            super::typed_map::import_map_value(ctx, idx, entries, depth)
        }
        _ => Err(wings_abi::STATUS_INVALID_CONTROL),
    }
}

fn import_scalar_list(ctx: &mut HeapContext<'_>, vals: &[i64]) -> Result<i64, u32> {
    #[cfg(feature = "transfer-probe")]
    if !vals.is_empty() {
        crate::allocator::record_payload_copy(std::mem::size_of_val(vals));
    }
    let empty_layout = ctx.heap().heap.layout_for_index(0);
    let mut acc = ctx.allocate_managed(empty_layout, &[RecordValue::Unit])?;
    ctx.with_dynamic_roots([acc], 1, |ctx, roots| {
        for &value in vals.iter().rev() {
            ctx.checkpoint(true)?;
            let (tail, cons_layout) = {
                let heap = ctx.heap();
                let tail = heap
                    .heap
                    .import_reference(acc)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                (tail, heap.heap.layout_for_index(1))
            };
            acc = ctx.allocate_managed(
                cons_layout,
                &[RecordValue::Int(value), RecordValue::Ref(tail)],
            )?;
            roots.set(0, acc);
        }
        Ok(acc as i64)
    })
}

fn import_ref_or_scalar_list(
    ctx: &mut HeapContext<'_>,
    items: &[TypedValue],
    elem_ty: ValueType,
    depth: usize,
) -> Result<i64, u32> {
    let empty_layout = ctx.heap().heap.layout_for_index(0);
    let mut acc = ctx.allocate_managed(empty_layout, &[RecordValue::Unit])?;
    let is_ref = elem_ty.is_reference();
    ctx.with_dynamic_roots([acc, 0u64], 1, |ctx, roots| {
        for item in items.iter().rev() {
            ctx.checkpoint(true)?;
            let head_raw = import_typed_value_ctx(ctx, item, elem_ty, depth + 1)?;
            if is_ref {
                roots.set(1, head_raw as u64);
                roots.set_count(2);
            }
            let (head_val, tail_ref, cons_layout) = {
                let heap = ctx.heap();
                let tail_ref = heap
                    .heap
                    .import_reference(acc)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                if is_ref {
                    let head_ref = heap
                        .heap
                        .import_reference(head_raw as u64)
                        .map_err(|_| STATUS_INVALID_ROOT)?;
                    (
                        RecordValue::Ref(head_ref),
                        tail_ref,
                        heap.heap.layout_for_index(2),
                    )
                } else {
                    (
                        RecordValue::Int(head_raw),
                        tail_ref,
                        heap.heap.layout_for_index(1),
                    )
                }
            };
            acc = ctx.allocate_managed(cons_layout, &[head_val, RecordValue::Ref(tail_ref)])?;
            roots.set(0, acc);
            roots.set_count(1);
        }
        Ok(acc as i64)
    })
}
