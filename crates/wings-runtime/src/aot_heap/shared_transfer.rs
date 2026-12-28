use super::collect::{GcEscalation, collect_for_retry};
use super::hibernate::root_incoming;
use super::transfer::import_bytes;
use super::*;
use wings_abi::{
    STATUS_HEAP_EXHAUSTED, STATUS_INVALID_CONTROL, STATUS_INVALID_ROOT, ScalarContext,
};

impl AotHeap {
    pub(super) fn share_bytes_for_transfer(
        &mut self,
        reference: HeapRef,
        is_string: bool,
    ) -> Result<Option<Arc<[u8]>>, u32> {
        if self.has_byte_undos_for(reference) {
            return Ok(None);
        }
        self.heap
            .share_buffer(reference, is_string, self.committed_ref())
            .map_err(|_| STATUS_INVALID_ROOT)
    }
}

pub(super) unsafe fn allocate_int_slice_tail(
    context: &mut ScalarContext,
    source: HeapRef,
    start: usize,
    len: usize,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut source = source;
    let mut gc = GcEscalation::None;
    loop {
        let allow_grow = gc != GcEscalation::None || !unsafe { &*pointer }.heap.has_young();
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { &mut *pointer };
            match heap.heap.allocate_int_slice_tail_chunk(
                source,
                start,
                len,
                &mut cursor,
                allow_grow,
            ) {
                Ok(crate::heap::SlotAlloc::Done(reference)) => return Ok(reference.encoded()),
                Ok(crate::heap::SlotAlloc::Yield) => {}
                Ok(crate::heap::SlotAlloc::NeedGc) | Err(_) => break,
            }
        }
        let source_encoded = source.encoded();
        let frame = wings_abi::ShadowFrame {
            previous: context.roots,
            slots: &source_encoded,
            count: 1,
        };
        let prev_roots = context.roots;
        context.roots = &frame;
        let gc_res = unsafe { collect_for_retry(context, &mut gc) };
        context.roots = prev_roots;
        if !gc_res? {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
        source = unsafe { &*pointer }
            .heap
            .import_reference(source_encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?;
    }
}

pub(super) unsafe fn import_shared_int_slice(
    context: &mut ScalarContext,
    shared: std::sync::Arc<[u8]>,
    start: usize,
    len: usize,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let buffer = {
        let mut gc = GcEscalation::None;
        loop {
            match unsafe { &*pointer }
                .heap
                .prepare_shared_bytes(std::sync::Arc::clone(&shared))
            {
                Ok(buffer) => break buffer,
                Err(_) => {
                    if !unsafe { collect_for_retry(context, &mut gc) }? {
                        return Err(STATUS_HEAP_EXHAUSTED);
                    }
                }
            }
        }
    };
    let mut buffer = Some(buffer);
    let mut gc = GcEscalation::None;
    loop {
        let allow_grow = gc != GcEscalation::None || !unsafe { &*pointer }.heap.has_young();
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { &mut *pointer };
            match heap.heap.allocate_int_slice_chunk_opt(
                &mut buffer,
                start,
                len,
                &mut cursor,
                allow_grow,
            ) {
                Ok(crate::heap::SlotAlloc::Done(reference)) => return Ok(reference.encoded()),
                Ok(crate::heap::SlotAlloc::Yield) => {}
                Ok(crate::heap::SlotAlloc::NeedGc) | Err(_) => break,
            }
        }
        if !unsafe { collect_for_retry(context, &mut gc) }? {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
    }
}

pub(crate) unsafe fn import_single_shared_int_list(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    shared: &crate::message_values::SharedIntList,
) -> Result<(), u32> {
    let index = usize::from(shared.arg_index);
    if index >= arguments.len() || arguments.len() > 64 {
        return Err(STATUS_INVALID_CONTROL);
    }
    if context.heap_data.is_null() {
        return Err(STATUS_HEAP_EXHAUSTED);
    }
    crate::execution::runtime_checkpoint(context, true)?;
    let encoded = unsafe {
        import_shared_int_slice(
            context,
            std::sync::Arc::clone(&shared.data),
            shared.start as usize,
            shared.len as usize,
        )
    }?;
    unsafe { root_incoming(context, index, encoded) }?;
    arguments[index] = encoded as i64;
    Ok(())
}

pub(super) unsafe fn export_typed_shared_int_slice(
    context: &mut ScalarContext,
    data: std::sync::Arc<[u8]>,
    slice_start: usize,
    slice_len: usize,
    nodes: &mut usize,
    total_bytes: &mut usize,
    overflow_status: u32,
) -> Result<crate::message_values::TypedValue, u32> {
    use crate::message_values::{
        MAX_MESSAGE_BYTES, MAX_TYPED_LIST_NODES, SharedIntSlice, TypedValue,
    };
    *nodes = nodes.saturating_add(slice_len);
    *total_bytes = total_bytes.saturating_add(slice_len.saturating_mul(8));
    if *nodes > MAX_TYPED_LIST_NODES || *total_bytes > MAX_MESSAGE_BYTES {
        return Err(overflow_status);
    }
    if slice_len >= crate::heap::SHARED_INT_LIST_THRESHOLD
        && slice_len.saturating_mul(16) >= data.len()
    {
        let mut rem = slice_len.div_ceil(16);
        while rem > 0 {
            rem -= crate::execution::runtime_checkpoint_batch(context, rem)?;
        }
        return Ok(TypedValue::SharedIntList(SharedIntSlice {
            data,
            start: slice_start as u32,
            len: slice_len as u32,
        }));
    }
    let mut values = Vec::new();
    values
        .try_reserve_exact(slice_len)
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
    for i in 0..slice_len {
        values.push(crate::heap::decode_int_slice_at(&data, slice_start + i));
    }
    #[cfg(feature = "transfer-probe")]
    if !values.is_empty() {
        crate::allocator::record_payload_copy(values.len() * std::mem::size_of::<i64>());
    }
    Ok(TypedValue::IntList(values))
}

pub(super) unsafe fn import_shared_scalar_list(
    context: &mut ScalarContext,
    slice: &crate::message_values::SharedIntSlice,
) -> Result<i64, u32> {
    if slice.is_empty() {
        let layout = unsafe { &*context.heap_data.cast::<AotHeap>() }
            .heap
            .layout_for_index(0);
        let encoded = unsafe { allocate_managed(context, layout, &[RecordValue::Unit]) }?;
        return Ok(encoded as i64);
    }
    let encoded = unsafe {
        import_shared_int_slice(
            context,
            std::sync::Arc::clone(&slice.data),
            slice.start as usize,
            slice.len as usize,
        )
    }?;
    Ok(encoded as i64)
}

pub(crate) unsafe fn import_single_shared_bytes(
    context: &mut ScalarContext,
    arguments: &mut [i64],
    payload: &crate::scheduler::SingleSharedBytes,
) -> Result<(), u32> {
    if arguments.len() > 64 || (arguments.len() < 64 && payload.mask >> arguments.len() != 0) {
        return Err(STATUS_INVALID_CONTROL);
    }
    if context.heap_data.is_null() {
        return Err(STATUS_HEAP_EXHAUSTED);
    }
    let mut bits = payload.mask;
    while bits != 0 {
        let index = bits.trailing_zeros() as usize;
        bits &= bits - 1;
        let bit = 1u64 << index;
        crate::execution::runtime_checkpoint(context, true)?;
        let is_string = (payload.string_mask & bit) != 0;
        let encoded = if (payload.shared_mask & bit) != 0 {
            unsafe {
                import_shared_bytes(
                    context,
                    std::sync::Arc::clone(&payload.shared),
                    is_string,
                    payload.char_len.map(|n| n as usize),
                )
            }?
        } else if is_string {
            unsafe { import_validated_string(context, &[], Some(0)) }?
        } else {
            unsafe { import_bytes(context, &[]) }?
        };
        unsafe { root_incoming(context, index, encoded) }?;
        arguments[index] = encoded as i64;
    }
    Ok(())
}

pub(super) unsafe fn import_validated_string(
    context: &mut ScalarContext,
    data: &[u8],
    cached_chars: Option<usize>,
) -> Result<u64, u32> {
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
    let char_len = match cached_chars {
        Some(cached) => {
            debug_assert_eq!(
                Some(cached),
                std::str::from_utf8(data).ok().map(|s| s.chars().count()),
                "cached char_len must match the payload bytes"
            );
            cached
        }
        None if data.is_ascii() => data.len(),
        None => {
            // SAFETY: `validated_utf8_mask` is set exclusively from already-validated
            // managed `STRING_LAYOUT` slots or Rust `&str` host inputs.
            debug_assert!(std::str::from_utf8(data).is_ok());
            unsafe { std::str::from_utf8_unchecked(data) }
                .chars()
                .count()
        }
    };
    let mut buffer = Some(buffer);
    let mut gc = GcEscalation::None;
    loop {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            match unsafe { &mut *pointer }.heap.allocate_string_chunk(
                &mut buffer,
                char_len,
                &mut cursor,
            ) {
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

pub(super) unsafe fn import_shared_bytes(
    context: &mut ScalarContext,
    shared: std::sync::Arc<[u8]>,
    is_string: bool,
    cached_chars: Option<usize>,
) -> Result<u64, u32> {
    let char_len = if is_string {
        match cached_chars {
            Some(c) => c,
            None => {
                super::strings::count_utf8_slice(&shared).ok_or(wings_abi::STATUS_INVALID_STRING)?
            }
        }
    } else {
        0
    };
    let pointer = context.heap_data.cast::<AotHeap>();
    let buffer = {
        let mut gc = GcEscalation::None;
        loop {
            match unsafe { &*pointer }
                .heap
                .prepare_shared_bytes(std::sync::Arc::clone(&shared))
            {
                Ok(buffer) => break buffer,
                Err(_) => {
                    if !unsafe { collect_for_retry(context, &mut gc) }? {
                        return Err(STATUS_HEAP_EXHAUSTED);
                    }
                }
            }
        }
    };
    let mut buffer = Some(buffer);
    let mut gc = GcEscalation::None;
    loop {
        let allow_grow = gc != GcEscalation::None || !unsafe { &*pointer }.heap.has_young();
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let heap = unsafe { &mut *pointer };
            let result = if is_string {
                heap.heap
                    .allocate_string_chunk_opt(&mut buffer, char_len, &mut cursor, allow_grow)
            } else {
                let layout = if is_string {
                    wings_abi::HEAP_LAYOUT_STRING
                } else {
                    wings_abi::HEAP_LAYOUT_BYTES
                };
                heap.heap
                    .allocate_bytes_chunk_opt(&mut buffer, &mut cursor, allow_grow, layout)
            };
            match result {
                Ok(crate::heap::SlotAlloc::Done(reference)) => return Ok(reference.encoded()),
                Ok(crate::heap::SlotAlloc::Yield) => {}
                Ok(crate::heap::SlotAlloc::NeedGc) | Err(_) => break,
            }
        }
        if !unsafe { collect_for_retry(context, &mut gc) }? {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
    }
}

pub(super) unsafe fn handle_list_query(
    context: &mut ScalarContext,
    operation: u32,
    argument: u64,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let Ok(reference) = unsafe { &*pointer }.list_reference(argument) else {
        return Err(STATUS_INVALID_ROOT);
    };
    let empty = unsafe { &*pointer }
        .heap
        .has_layout(reference, unsafe { &*pointer }.heap.layout_for_index(0))
        .unwrap_or(false);
    if operation == HEAP_IS_EMPTY_INTS {
        return Ok(u64::from(empty));
    }
    if empty {
        return Err(STATUS_EMPTY_LIST);
    }
    let slice = unsafe { &*pointer }
        .heap
        .int_slice_view(reference)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    if let Some((bytes, start, len)) = slice {
        if operation == HEAP_HEAD_INT {
            return Ok(crate::heap::decode_int_slice_at(bytes, start) as u64);
        }
        if operation != HEAP_TAIL_INTS {
            return Err(STATUS_INVALID_ROOT);
        }
        if len <= 1 {
            if let Some(cached) = unsafe { &*pointer }.valid_cached_empty_list() {
                return Ok(cached.encoded());
            }
            let layout = unsafe { &*pointer }.heap.layout_for_index(0);
            let v = unsafe { allocate_managed(context, layout, &[RecordValue::Unit]) }?;
            let h = unsafe { &mut *pointer };
            let valid = h.heap.import_reference(v).ok();
            h.set_cached_empty_list_ref(valid);
            return Ok(v);
        }
        return unsafe { allocate_int_slice_tail(context, reference, start + 1, len - 1) };
    }
    let heap = unsafe { &mut *pointer };
    let expected = if matches!(operation, HEAP_HEAD_INT | HEAP_TAIL_INTS) {
        heap.heap.layout_for_index(1)
    } else {
        heap.heap.layout_for_index(2)
    };
    if !heap.heap.has_layout(reference, expected).unwrap_or(false) {
        return Err(STATUS_INVALID_ROOT);
    }
    let field = usize::from(matches!(operation, HEAP_TAIL_INTS | HEAP_TAIL_REFS));
    match heap.heap.get(reference, field) {
        Ok(RecordValue::Int(value)) if operation == HEAP_HEAD_INT => Ok(value as u64),
        Ok(RecordValue::Ref(r)) if operation != HEAP_HEAD_INT => Ok(r.encoded()),
        _ => Err(STATUS_INVALID_ROOT),
    }
}
