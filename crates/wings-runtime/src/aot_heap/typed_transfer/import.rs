use super::*;

#[cfg(test)]
pub(in crate::aot_heap) unsafe fn import_typed_value(
    context: &mut ScalarContext,
    value: &TypedValue,
    ty: ValueType,
    depth: usize,
) -> Result<i64, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context)? };
    import_typed_value_ctx(&mut ctx, value, ty, depth)
}

pub(in crate::aot_heap) fn import_typed_value_ctx(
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
            crate::aot_heap::shared_transfer::import_shared_scalar_list(ctx, slice)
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
            crate::aot_heap::typed_map::import_map_value(ctx, idx, entries, depth)
        }
        (ValueType::MapRef(idx), TypedValue::SharedScalarMap(shared)) => {
            crate::aot_heap::typed_map::import_shared_scalar_map(ctx, idx, shared)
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
