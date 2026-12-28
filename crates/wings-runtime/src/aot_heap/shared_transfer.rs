//! Zero-copy shared `Arc<[u8]>` and int-slice transfer and list-query helpers.

use super::collect::GcEscalation;
use super::context::HeapContext;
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

fn prepare_shared_buffer(
    ctx: &mut HeapContext<'_>,
    shared: &Arc<[u8]>,
) -> Result<crate::heap::ByteBuffer, u32> {
    let mut gc = GcEscalation::None;
    loop {
        match ctx.heap().heap.prepare_shared_bytes(Arc::clone(shared)) {
            Ok(buffer) => return Ok(buffer),
            Err(_) => {
                if !ctx.collect_for_retry(&mut gc)? {
                    return Err(STATUS_HEAP_EXHAUSTED);
                }
            }
        }
    }
}

fn allocate_int_slice_tail(
    ctx: &mut HeapContext<'_>,
    mut source: HeapRef,
    start: usize,
    len: usize,
) -> Result<u64, u32> {
    let mut gc = GcEscalation::None;
    loop {
        let allow_grow = gc != GcEscalation::None || !ctx.heap().heap.has_young();
        let mut cursor = 0;
        loop {
            ctx.checkpoint(true)?;
            match ctx.heap_mut().heap.allocate_int_slice_tail_chunk(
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
        let collected = ctx.with_root(source_encoded, |ctx| ctx.collect_for_retry(&mut gc))?;
        if !collected {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
        source = ctx
            .heap()
            .heap
            .import_reference(source_encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?;
    }
}

fn import_shared_int_slice_ctx(
    ctx: &mut HeapContext<'_>,
    shared: Arc<[u8]>,
    start: usize,
    len: usize,
) -> Result<u64, u32> {
    let mut buffer = Some(prepare_shared_buffer(ctx, &shared)?);
    let mut gc = GcEscalation::None;
    loop {
        let allow_grow = gc != GcEscalation::None || !ctx.heap().heap.has_young();
        let mut cursor = 0;
        loop {
            ctx.checkpoint(true)?;
            match ctx.heap_mut().heap.allocate_int_slice_chunk_opt(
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
        if !ctx.collect_for_retry(&mut gc)? {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
    }
}

pub(super) unsafe fn import_shared_int_slice(
    context: &mut ScalarContext,
    shared: Arc<[u8]>,
    start: usize,
    len: usize,
) -> Result<u64, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` with initialized `heap_data`.
    let mut ctx = unsafe { HeapContext::new(context)? };
    import_shared_int_slice_ctx(&mut ctx, shared, start, len)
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
    // SAFETY: `context.heap_data` was checked non-null above; caller upholds lifetime/exclusivity.
    let encoded = unsafe {
        import_shared_int_slice(
            context,
            Arc::clone(&shared.data),
            shared.start as usize,
            shared.len as usize,
        )
    }?;
    // SAFETY: `context` holds the active `AotHeap`.
    unsafe { root_incoming(context, index, encoded) }?;
    arguments[index] = encoded as i64;
    Ok(())
}

pub(super) unsafe fn export_typed_shared_int_slice(
    context: &mut ScalarContext,
    data: Arc<[u8]>,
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
    // SAFETY: Caller passes a valid `ScalarContext` with initialized `heap_data`.
    let mut ctx = unsafe { HeapContext::new(context)? };
    if slice.is_empty() {
        let layout = ctx.heap().heap.layout_for_index(0);
        let encoded = ctx.allocate_managed(layout, &[RecordValue::Unit])?;
        return Ok(encoded as i64);
    }
    let encoded = import_shared_int_slice_ctx(
        &mut ctx,
        Arc::clone(&slice.data),
        slice.start as usize,
        slice.len as usize,
    )?;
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
            // SAFETY: `context.heap_data` is non-null and valid for this call.
            unsafe {
                import_shared_bytes(
                    context,
                    Arc::clone(&payload.shared),
                    is_string,
                    payload.char_len.map(|n| n as usize),
                )
            }?
        } else if is_string {
            // SAFETY: `context.heap_data` is non-null and valid for this call.
            unsafe { import_validated_string(context, &[], Some(0)) }?
        } else {
            // SAFETY: `context.heap_data` is non-null and valid for this call.
            unsafe { import_bytes(context, &[]) }?
        };
        // SAFETY: `context.heap_data` is non-null and valid for this call.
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
    // SAFETY: Caller passes a valid `ScalarContext` with initialized `heap_data`.
    let mut ctx = unsafe { HeapContext::new(context)? };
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
    ctx.commit_string(buffer, char_len)
}

pub(super) unsafe fn import_shared_bytes(
    context: &mut ScalarContext,
    shared: Arc<[u8]>,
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
    // SAFETY: Caller passes a valid `ScalarContext` with initialized `heap_data`.
    let mut ctx = unsafe { HeapContext::new(context)? };
    let mut buffer = Some(prepare_shared_buffer(&mut ctx, &shared)?);
    let mut gc = GcEscalation::None;
    loop {
        let allow_grow = gc != GcEscalation::None || !ctx.heap().heap.has_young();
        let mut cursor = 0;
        loop {
            ctx.checkpoint(true)?;
            let heap = ctx.heap_mut();
            let result = if is_string {
                heap.heap
                    .allocate_string_chunk_opt(&mut buffer, char_len, &mut cursor, allow_grow)
            } else {
                heap.heap.allocate_bytes_chunk_opt(
                    &mut buffer,
                    &mut cursor,
                    allow_grow,
                    wings_abi::HEAP_LAYOUT_BYTES,
                )
            };
            match result {
                Ok(crate::heap::SlotAlloc::Done(reference)) => return Ok(reference.encoded()),
                Ok(crate::heap::SlotAlloc::Yield) => {}
                Ok(crate::heap::SlotAlloc::NeedGc) | Err(_) => break,
            }
        }
        if !ctx.collect_for_retry(&mut gc)? {
            return Err(STATUS_HEAP_EXHAUSTED);
        }
    }
}

pub(super) fn handle_list_query(
    ctx: &mut HeapContext<'_>,
    operation: u32,
    argument: u64,
) -> Result<u64, u32> {
    let (reference, empty, slice_head_or_tail) = {
        let heap = ctx.heap();
        let reference = heap
            .list_reference(argument)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let empty = heap
            .heap
            .has_layout(reference, heap.heap.layout_for_index(0))
            .unwrap_or(false);
        if operation == HEAP_IS_EMPTY_INTS {
            return Ok(u64::from(empty));
        }
        if empty {
            return Err(STATUS_EMPTY_LIST);
        }
        let slice = heap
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
            (reference, false, Some((start, len)))
        } else {
            (reference, false, None)
        }
    };
    let _ = empty;
    if let Some((start, len)) = slice_head_or_tail {
        if len <= 1 {
            if let Some(cached) = ctx.heap().valid_cached_empty_list() {
                return Ok(cached.encoded());
            }
            let layout = ctx.heap().heap.layout_for_index(0);
            let value = ctx.allocate_managed(layout, &[RecordValue::Unit])?;
            let heap = ctx.heap_mut();
            let valid = heap.heap.import_reference(value).ok();
            heap.set_cached_empty_list_ref(valid);
            return Ok(value);
        }
        return allocate_int_slice_tail(ctx, reference, start + 1, len - 1);
    }
    let heap = ctx.heap();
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
