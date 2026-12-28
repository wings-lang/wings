use wings_abi::{
    HEAP_BYTES_SLICE, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_BYTES, STATUS_INVALID_CONTROL,
    STATUS_INVALID_ROOT, ScalarContext,
};

use crate::heap::{ByteBuffer, HeapRef};

use super::AotHeap;
use super::collect::{GcEscalation, collect_for_retry};
use super::ops::{acquire_managed_buffer, heap_mut, heap_ref};

pub(super) unsafe fn pack_call(
    context: &mut ScalarContext,
    operation: u32,
    argument: u64,
    output: *mut u64,
) -> u32 {
    if argument == 0 {
        return STATUS_INVALID_CONTROL;
    }
    let scratch = argument as usize as *const u64;
    let count = unsafe { *scratch } as usize;
    if count > wings_abi::MAX_FORMAT_PIECES {
        return STATUS_INVALID_CONTROL;
    }
    let result = if operation == wings_abi::HEAP_JSON_EXTEND {
        let values = unsafe { std::slice::from_raw_parts(scratch.add(1), count) };
        unsafe { super::json_ops::extend_array(context, values) }
    } else {
        let parts = unsafe { std::slice::from_raw_parts(scratch.add(1).cast::<[u64; 2]>(), count) };
        if operation == wings_abi::HEAP_PACK_BYTES {
            unsafe { pack_bytes(context, parts) }
        } else {
            unsafe { super::json_ops::pack_object(context, parts) }
        }
    };
    match result {
        Ok(value) => {
            unsafe { *output = value };
            wings_abi::STATUS_OK
        }
        Err(status) => status,
    }
}

unsafe fn copy_bytes_range(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
    source: HeapRef,
    src_start: usize,
    len: usize,
    buffer: &mut ByteBuffer,
) -> Result<(), u32> {
    let mut copied = 0usize;
    while copied < len {
        let batch =
            crate::execution::runtime_checkpoint_batch(context, (len - copied).div_ceil(256))?;
        let end = copied.saturating_add(batch.saturating_mul(256)).min(len);
        let heap = unsafe { heap_ref(pointer) };
        let bytes = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
        #[cfg(feature = "transfer-probe")]
        crate::allocator::record_payload_copy(end - copied);
        buffer
            .as_mut_vec()
            .extend_from_slice(&bytes[src_start + copied..src_start + end]);
        copied = end;
    }
    Ok(())
}

pub(super) unsafe fn commit_buffer(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
    buffer: ByteBuffer,
) -> Result<u64, u32> {
    let mut buffer = Some(buffer);
    let mut gc = GcEscalation::None;
    loop {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let result = unsafe { heap_mut(pointer) }
                .heap
                .allocate_bytes_chunk(&mut buffer, &mut cursor);
            match result {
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

pub(super) unsafe fn pack_bytes(
    context: &mut ScalarContext,
    parts: &[[u64; 2]],
) -> Result<u64, u32> {
    use wings_abi::{
        PACK_BYTES, PACK_I64_BE, PACK_U8, PACK_U16_BE, PACK_U16_LE, PACK_U32_BE, PACK_U32_LE,
    };
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut total = 0usize;
    let heap = unsafe { heap_ref(pointer) };
    for &[tag, value] in parts {
        total += match tag {
            PACK_U8 if value <= u64::from(u8::MAX) => 1,
            PACK_U16_BE | PACK_U16_LE if value <= u64::from(u16::MAX) => 2,
            PACK_U32_BE | PACK_U32_LE if value <= u64::from(u32::MAX) => 4,
            PACK_I64_BE => 8,
            PACK_BYTES => {
                let reference = heap
                    .heap
                    .import_reference(value)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                heap.heap
                    .bytes(reference)
                    .map_err(|_| STATUS_INVALID_ROOT)?
                    .len()
            }
            _ => return Err(STATUS_INVALID_BYTES),
        };
        if total > crate::heap::MAX_BYTES {
            return Err(STATUS_INVALID_BYTES);
        }
    }
    let mut buffer = unsafe { acquire_managed_buffer(context, total) }?;
    for &[tag, value] in parts {
        match tag {
            PACK_U8 => buffer.as_mut_vec().push(value as u8),
            PACK_U16_BE => buffer
                .as_mut_vec()
                .extend_from_slice(&(value as u16).to_be_bytes()),
            PACK_U16_LE => buffer
                .as_mut_vec()
                .extend_from_slice(&(value as u16).to_le_bytes()),
            PACK_U32_BE => buffer
                .as_mut_vec()
                .extend_from_slice(&(value as u32).to_be_bytes()),
            PACK_U32_LE => buffer
                .as_mut_vec()
                .extend_from_slice(&(value as u32).to_le_bytes()),
            PACK_I64_BE => buffer.as_mut_vec().extend_from_slice(&value.to_be_bytes()),
            PACK_BYTES => {
                let heap = unsafe { heap_ref(pointer) };
                let reference = heap
                    .heap
                    .import_reference(value)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                let length = heap
                    .heap
                    .bytes(reference)
                    .map_err(|_| STATUS_INVALID_ROOT)?
                    .len();
                unsafe { copy_bytes_range(context, pointer, reference, 0, length, &mut buffer) }?;
            }
            _ => return Err(STATUS_INVALID_CONTROL),
        }
    }
    unsafe { commit_buffer(context, pointer, buffer) }
}

pub(super) unsafe fn bytes_slice_or_concat(
    context: &mut ScalarContext,
    operation: u32,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    if operation == HEAP_BYTES_SLICE {
        let (source, start, len) = {
            let heap = unsafe { heap_ref(pointer) };
            let source = heap
                .heap
                .import_reference(arguments[0] as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let bytes = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
            let start = usize::try_from(arguments[1]).map_err(|_| STATUS_INVALID_BYTES)?;
            let len = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_BYTES)?;
            let end = start.checked_add(len).ok_or(STATUS_INVALID_BYTES)?;
            if end > bytes.len() {
                return Err(STATUS_INVALID_BYTES);
            }
            (source, start, len)
        };
        let heap = unsafe { heap_mut(pointer) };
        if !heap.has_byte_undos_for(source)
            && let Some(view) = heap.heap.try_byte_view(source, start, len)
        {
            return unsafe { commit_buffer(context, pointer, view) };
        }
        let mut buffer = unsafe { acquire_managed_buffer(context, len) }?;
        unsafe { copy_bytes_range(context, pointer, source, start, len, &mut buffer) }?;
        return unsafe { commit_buffer(context, pointer, buffer) };
    }
    let (left, left_len, right, right_len, total_len) = {
        let heap = unsafe { heap_ref(pointer) };
        let left = heap
            .heap
            .import_reference(arguments[0] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let right = heap
            .heap
            .import_reference(arguments[1] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let left_len = heap
            .heap
            .bytes(left)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        let right_len = heap
            .heap
            .bytes(right)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        let total_len = left_len
            .checked_add(right_len)
            .filter(|len| *len <= crate::heap::MAX_BYTES)
            .ok_or(STATUS_INVALID_BYTES)?;
        (left, left_len, right, right_len, total_len)
    };
    if left_len == 0 || right_len == 0 {
        let source = if left_len == 0 { right } else { left };
        let heap = unsafe { heap_mut(pointer) };
        if !heap.has_byte_undos_for(source)
            && let Some(view) = heap.heap.try_byte_view(source, 0, total_len)
        {
            return unsafe { commit_buffer(context, pointer, view) };
        }
    }
    let mut buffer = unsafe { acquire_managed_buffer(context, total_len) }?;
    unsafe { copy_bytes_range(context, pointer, left, 0, left_len, &mut buffer) }?;
    unsafe { copy_bytes_range(context, pointer, right, 0, right_len, &mut buffer) }?;
    unsafe { commit_buffer(context, pointer, buffer) }
}

pub(crate) unsafe fn allocate_host_bytes(
    context: &mut ScalarContext,
    bytes: &[u8],
) -> Result<u64, u32> {
    if context.heap_data.is_null() {
        return Err(STATUS_INVALID_CONTROL);
    }
    unsafe { AotHeap::sync_from_context_ptr(context) };
    let result = unsafe { allocate_host_bytes_inner(context, bytes) };
    unsafe { AotHeap::sync_to_context_ptr(context) };
    result
}

unsafe fn allocate_host_bytes_inner(context: &mut ScalarContext, bytes: &[u8]) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let mut buffer = unsafe { acquire_managed_buffer(context, bytes.len()) }?;
    buffer.as_mut_vec().extend_from_slice(bytes);
    unsafe { commit_buffer(context, pointer, buffer) }
}
