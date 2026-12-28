use wings_abi::{
    MAX_LIST_DEPTH, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT, ScalarContext, ShadowFrame,
    ValueType,
};

use crate::heap::RecordValue;
use crate::message_values::{
    MAX_MESSAGE_BYTES, MAX_TYPED_LIST_NODES, SharedIntSlice, TypedBuffer, TypedValue,
};

use super::{AotHeap, allocate_managed, transfer};

pub(super) struct RootGuard {
    pub(super) context: *mut ScalarContext,
    pub(super) prev: *const ShadowFrame,
}

impl Drop for RootGuard {
    fn drop(&mut self) {
        unsafe { (*self.context).roots = self.prev };
    }
}

pub(crate) unsafe fn export_typed_list_root(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    let mut nodes = 0usize;
    let mut total_bytes = 0usize;
    unsafe {
        export_list_value(
            context,
            encoded,
            0,
            &mut nodes,
            &mut total_bytes,
            overflow_status,
        )
    }
}

unsafe fn export_list_value(
    context: &mut ScalarContext,
    encoded: i64,
    depth: usize,
    nodes: &mut usize,
    total_bytes: &mut usize,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(overflow_status);
    }
    *nodes = nodes.saturating_add(1);
    if *nodes > MAX_TYPED_LIST_NODES {
        return Err(overflow_status);
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let head_layout = {
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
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
        if let Some((data, slice_start, slice_len)) = {
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
            heap.list_int_slice_shared(encoded)?
        } {
            return unsafe {
                super::shared_transfer::export_typed_shared_int_slice(
                    context,
                    data,
                    slice_start,
                    slice_len,
                    nodes,
                    total_bytes,
                    overflow_status,
                )
            };
        }
        let mut values = Vec::new();
        let mut current = encoded;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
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
                if *nodes > MAX_TYPED_LIST_NODES || *total_bytes > MAX_MESSAGE_BYTES {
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
            if *nodes > MAX_TYPED_LIST_NODES || *total_bytes > MAX_MESSAGE_BYTES {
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
            let _ = unsafe { &mut *pointer }.heap.try_promote_cons_to_int_slice(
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
        crate::execution::runtime_checkpoint(context, true)?;
        let (head_ref, tail) = {
            let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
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
        let exported = unsafe {
            export_ref_value(
                context,
                head_ref.encoded() as i64,
                depth + 1,
                nodes,
                total_bytes,
                overflow_status,
            )
        }?;
        items.try_reserve(1).map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        items.push(exported);
        current = tail;
    }
    Ok(TypedValue::List(items))
}

pub(super) unsafe fn export_ref_value(
    context: &mut ScalarContext,
    encoded: i64,
    depth: usize,
    nodes: &mut usize,
    total_bytes: &mut usize,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(overflow_status);
    }
    crate::execution::runtime_checkpoint(context, true)?;
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
    let reference = heap
        .heap
        .import_reference(encoded as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let buffer = heap
        .heap
        .string_view(reference)
        .map(|(data, chars)| (data.len(), Some(chars as u32)))
        .or_else(|_| heap.heap.bytes(reference).map(|data| (data.len(), None)));
    if let Ok((len, chars)) = buffer {
        *nodes = nodes.saturating_add(1);
        *total_bytes = total_bytes.saturating_add(len);
        if *nodes > MAX_TYPED_LIST_NODES || *total_bytes > MAX_MESSAGE_BYTES {
            return Err(overflow_status);
        }
        let is_string = chars.is_some();
        if len >= crate::heap::SHARED_BYTES_THRESHOLD
            && let Some(shared) =
                unsafe { &mut *pointer }.share_bytes_for_transfer(reference, is_string)?
        {
            let mut chunks = len.div_ceil(256);
            while chunks > 0 {
                chunks -= crate::execution::runtime_checkpoint_batch(context, chunks)?;
            }
            return Ok(TypedValue::Buffer(TypedBuffer::Shared(shared, chars)));
        }
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(len)
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        for offset in (0..len).step_by(256) {
            if offset != 0 {
                crate::execution::runtime_checkpoint(context, true)?;
            }
            let (data, _) =
                transfer::message_buffer_meta(unsafe { &*pointer }, reference, is_string)?;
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
    if heap.heap.is_map(reference) {
        return unsafe {
            super::typed_map::export_map_value(
                context,
                encoded,
                depth,
                nodes,
                total_bytes,
                overflow_status,
            )
        };
    }
    if heap.list_reference(encoded as u64).is_ok() {
        return unsafe {
            export_list_value(context, encoded, depth, nodes, total_bytes, overflow_status)
        };
    }
    let named_idx = heap
        .named_layouts()
        .iter()
        .position(|layout| {
            heap.heap
                .has_layout(reference, heap.heap.layout_for_index(layout.layout_index))
                .unwrap_or(false)
        })
        .ok_or(STATUS_INVALID_ROOT)?;
    let named = heap.named_layouts()[named_idx];
    *nodes = nodes.saturating_add(1);
    if *nodes > MAX_TYPED_LIST_NODES {
        return Err(overflow_status);
    }
    let mut fields = Vec::new();
    fields
        .try_reserve_exact(named.count)
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
    for (field_idx, &field_ty) in named.types.iter().enumerate().take(named.count) {
        crate::execution::runtime_checkpoint(context, true)?;
        let raw = unsafe { pointer.as_ref() }
            .ok_or(STATUS_INVALID_ROOT)?
            .heap
            .get(reference, field_idx)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let val = match (field_ty, raw) {
            (ValueType::Int | ValueType::Float, RecordValue::Int(v)) => TypedValue::Int(v),
            (ValueType::Bool, RecordValue::Bool(v)) => TypedValue::Bool(v),
            (ValueType::Unit, RecordValue::Unit) => TypedValue::Unit,
            (ValueType::Pid, RecordValue::Int(v)) if v >= 0 => TypedValue::Pid(v),
            (ty, RecordValue::Ref(r)) if ty.is_reference() => unsafe {
                export_ref_value(
                    context,
                    r.encoded() as i64,
                    depth + 1,
                    nodes,
                    total_bytes,
                    overflow_status,
                )
            }?,
            _ => return Err(STATUS_INVALID_ROOT),
        };
        fields.push(val);
    }
    Ok(TypedValue::Record(fields))
}

pub(super) unsafe fn import_typed_value(
    context: &mut ScalarContext,
    value: &TypedValue,
    ty: ValueType,
    depth: usize,
) -> Result<i64, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    crate::execution::runtime_checkpoint(context, true)?;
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
            let encoded = unsafe { transfer::import_bytes(context, data) }?;
            Ok(encoded as i64)
        }
        (ValueType::StringRef, TypedValue::Buffer(TypedBuffer::String(text))) => {
            let encoded =
                unsafe { transfer::import_validated_string(context, text.as_bytes(), None) }?;
            Ok(encoded as i64)
        }
        (
            ValueType::BytesRef | ValueType::StringRef | ValueType::JsonRef,
            TypedValue::Buffer(TypedBuffer::Shared(data, chars)),
        ) if chars.is_some() == matches!(ty, ValueType::StringRef | ValueType::JsonRef) => {
            let encoded = unsafe {
                transfer::import_shared_bytes(
                    context,
                    data.clone(),
                    chars.is_some(),
                    chars.map(|count| count as usize),
                )
            }?;
            Ok(encoded as i64)
        }
        (ValueType::ListRef, TypedValue::IntList(vals)) => unsafe {
            import_scalar_list(context, vals)
        },
        (ValueType::ListRef, TypedValue::SharedIntList(slice)) => unsafe {
            super::shared_transfer::import_shared_scalar_list(context, slice)
        },
        (ValueType::TypedListRef(idx), TypedValue::IntList(vals)) => {
            let elem_ty = unsafe { &*context.heap_data.cast::<AotHeap>() }
                .list_schemas()
                .get(usize::from(idx))
                .copied()
                .ok_or(STATUS_INVALID_ROOT)?;
            if elem_ty.is_reference() {
                if vals.is_empty() {
                    let layout = unsafe { &*context.heap_data.cast::<AotHeap>() }
                        .heap
                        .layout_for_index(0);
                    let encoded =
                        unsafe { allocate_managed(context, layout, &[RecordValue::Unit]) }?;
                    return Ok(encoded as i64);
                }
                return Err(wings_abi::STATUS_INVALID_CONTROL);
            }
            unsafe { import_scalar_list(context, vals) }
        }
        (ValueType::TypedListRef(idx), TypedValue::SharedIntList(slice)) => {
            let elem_ty = unsafe { &*context.heap_data.cast::<AotHeap>() }
                .list_schemas()
                .get(usize::from(idx))
                .copied()
                .ok_or(STATUS_INVALID_ROOT)?;
            if elem_ty.is_reference() {
                if slice.is_empty() {
                    let layout = unsafe { &*context.heap_data.cast::<AotHeap>() }
                        .heap
                        .layout_for_index(0);
                    let encoded =
                        unsafe { allocate_managed(context, layout, &[RecordValue::Unit]) }?;
                    return Ok(encoded as i64);
                }
                return Err(wings_abi::STATUS_INVALID_CONTROL);
            }
            unsafe { super::shared_transfer::import_shared_scalar_list(context, slice) }
        }
        (ValueType::ListRef, TypedValue::List(items)) => unsafe {
            import_ref_or_scalar_list(context, items, ValueType::Int, depth)
        },
        (ValueType::TypedListRef(idx), TypedValue::List(items)) => {
            let elem_ty = unsafe { &*context.heap_data.cast::<AotHeap>() }
                .list_schemas()
                .get(usize::from(idx))
                .copied()
                .ok_or(STATUS_INVALID_ROOT)?;
            unsafe { import_ref_or_scalar_list(context, items, elem_ty, depth) }
        }
        (ValueType::RecordRef(schema), TypedValue::Record(fields)) => {
            let (layout, field_types, count) = {
                let heap = unsafe { &*context.heap_data.cast::<AotHeap>() };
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
            let mut root_slots = [0u64; wings_abi::MAX_RECORD_FIELDS];
            let mut root_count = 0usize;
            let mut raw_values = [RecordValue::Unit; wings_abi::MAX_RECORD_FIELDS];
            let prev_roots = context.roots;
            let mut frame = ShadowFrame {
                previous: prev_roots,
                slots: root_slots.as_ptr(),
                count: 0,
            };
            let frame_ptr = std::ptr::addr_of_mut!(frame);
            context.roots = frame_ptr;
            let _guard = RootGuard {
                context: std::ptr::from_mut(context),
                prev: prev_roots,
            };
            for i in 0..count {
                let fty = field_types[i];
                let raw = unsafe { import_typed_value(context, &fields[i], fty, depth + 1) }?;
                if fty.is_reference() {
                    root_slots[root_count] = raw as u64;
                    root_count += 1;
                    unsafe { (*frame_ptr).count = root_count };
                    let r = unsafe { &*context.heap_data.cast::<AotHeap>() }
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
            let encoded = unsafe { allocate_managed(context, layout, &raw_values[..count]) }?;
            Ok(encoded as i64)
        }
        (ValueType::MapRef(idx), TypedValue::Map(entries)) => unsafe {
            super::typed_map::import_map_value(context, idx, entries, depth)
        },
        _ => Err(wings_abi::STATUS_INVALID_CONTROL),
    }
}

unsafe fn import_scalar_list(context: &mut ScalarContext, vals: &[i64]) -> Result<i64, u32> {
    #[cfg(feature = "transfer-probe")]
    if !vals.is_empty() {
        crate::allocator::record_payload_copy(std::mem::size_of_val(vals));
    }
    let empty_layout = unsafe { &*context.heap_data.cast::<AotHeap>() }
        .heap
        .layout_for_index(0);
    let mut acc = unsafe { allocate_managed(context, empty_layout, &[RecordValue::Unit]) }?;
    let mut root_slots = [acc];
    let prev_roots = context.roots;
    let frame = ShadowFrame {
        previous: prev_roots,
        slots: root_slots.as_ptr(),
        count: 1,
    };
    context.roots = &frame;
    let _guard = RootGuard {
        context: std::ptr::from_mut(context),
        prev: prev_roots,
    };
    for &value in vals.iter().rev() {
        crate::execution::runtime_checkpoint(context, true)?;
        let (tail, cons_layout) = {
            let heap = unsafe { &*context.heap_data.cast::<AotHeap>() };
            let tail = heap
                .heap
                .import_reference(acc)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            (tail, heap.heap.layout_for_index(1))
        };
        acc = unsafe {
            allocate_managed(
                context,
                cons_layout,
                &[RecordValue::Int(value), RecordValue::Ref(tail)],
            )
        }?;
        root_slots[0] = acc;
    }
    Ok(acc as i64)
}

unsafe fn import_ref_or_scalar_list(
    context: &mut ScalarContext,
    items: &[TypedValue],
    elem_ty: ValueType,
    depth: usize,
) -> Result<i64, u32> {
    let empty_layout = unsafe { &*context.heap_data.cast::<AotHeap>() }
        .heap
        .layout_for_index(0);
    let mut acc = unsafe { allocate_managed(context, empty_layout, &[RecordValue::Unit]) }?;
    let mut root_slots = [acc, 0u64];
    let prev_roots = context.roots;
    let mut frame = ShadowFrame {
        previous: prev_roots,
        slots: root_slots.as_ptr(),
        count: 1,
    };
    let frame_ptr = std::ptr::addr_of_mut!(frame);
    context.roots = frame_ptr;
    let _guard = RootGuard {
        context: std::ptr::from_mut(context),
        prev: prev_roots,
    };
    let is_ref = elem_ty.is_reference();
    for item in items.iter().rev() {
        crate::execution::runtime_checkpoint(context, true)?;
        let head_raw = unsafe { import_typed_value(context, item, elem_ty, depth + 1) }?;
        if is_ref {
            root_slots[1] = head_raw as u64;
            unsafe { (*frame_ptr).count = 2 };
        }
        let (head_val, tail_ref, cons_layout) = {
            let heap = unsafe { &*context.heap_data.cast::<AotHeap>() };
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
        acc = unsafe {
            allocate_managed(
                context,
                cons_layout,
                &[head_val, RecordValue::Ref(tail_ref)],
            )
        }?;
        root_slots[0] = acc;
        unsafe { (*frame_ptr).count = 1 };
    }
    Ok(acc as i64)
}
