//! Managed `bytes` slicing, concatenation, binary packing, and host-byte allocation.

use wings_abi::{
    HeapOp, STATUS_INVALID_BYTES, STATUS_INVALID_CONTROL, STATUS_INVALID_ROOT, ScalarContext,
};

use crate::heap::{ByteBuffer, HeapRef};

use super::AotHeap;
use super::context::HeapContext;

/// Dispatches `HEAP_PACK_BYTES`, `HEAP_PACK_OBJECT`, and `HEAP_JSON_EXTEND`.
///
/// # Safety
/// `argument` (when non-zero) must point to a compiled stack scratch slot
/// containing a `u64` piece count followed by `count` `u64` (or `[u64; 2]`)
/// entries, and `output` must be valid for writing one `u64`.
pub(super) unsafe fn pack_call(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    argument: u64,
    output: *mut u64,
) -> u32 {
    if argument == 0 {
        return STATUS_INVALID_CONTROL;
    }
    let scratch = argument as usize as *const u64;
    // SAFETY: Compiled pack ops place `count` at offset 0 of the scratch slot.
    let count = unsafe { *scratch } as usize;
    if count > wings_abi::MAX_FORMAT_PIECES {
        return STATUS_INVALID_CONTROL;
    }
    let result = if operation == HeapOp::JsonExtend {
        // SAFETY: Scratch holds `count <= MAX_FORMAT_PIECES` `u64` handles after word 0.
        let values = unsafe { std::slice::from_raw_parts(scratch.add(1), count) };
        super::json_ops::extend_array(ctx, values)
    } else {
        // SAFETY: Scratch holds `count <= MAX_FORMAT_PIECES` `[u64; 2]` pairs after word 0.
        let parts = unsafe { std::slice::from_raw_parts(scratch.add(1).cast::<[u64; 2]>(), count) };
        if operation == HeapOp::PackBytes {
            pack_bytes(ctx, parts)
        } else {
            super::json_ops::pack_object(ctx, parts)
        }
    };
    match result {
        Ok(value) => {
            // SAFETY: Caller verified `output` is a non-null writable result slot.
            unsafe { *output = value };
            wings_abi::STATUS_OK
        }
        Err(status) => status,
    }
}

fn copy_bytes_range(
    ctx: &mut HeapContext<'_>,
    source: HeapRef,
    src_start: usize,
    len: usize,
    buffer: &mut ByteBuffer,
) -> Result<(), u32> {
    let mut copied = 0usize;
    while copied < len {
        let batch = ctx.checkpoint_byte_batch(len - copied)?;
        let end = copied.saturating_add(batch.saturating_mul(256)).min(len);
        let bytes = ctx
            .heap()
            .heap
            .bytes(source)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        #[cfg(feature = "transfer-probe")]
        crate::allocator::record_payload_copy(end - copied);
        buffer
            .as_mut_vec()
            .extend_from_slice(&bytes[src_start + copied..src_start + end]);
        copied = end;
    }
    Ok(())
}

pub(super) fn pack_bytes(ctx: &mut HeapContext<'_>, parts: &[[u64; 2]]) -> Result<u64, u32> {
    use wings_abi::{
        PACK_BYTES, PACK_I64_BE, PACK_U8, PACK_U16_BE, PACK_U16_LE, PACK_U32_BE, PACK_U32_LE,
    };
    let mut total = 0usize;
    {
        let heap = ctx.heap();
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
                ctx.record_limit(
                    "pack_bytes",
                    crate::LimitKind::ValueBytes,
                    total as u64,
                    crate::heap::MAX_BYTES as u64,
                    None,
                );
                return Err(STATUS_INVALID_BYTES);
            }
        }
    }
    let mut buffer = ctx.acquire_buffer(total)?;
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
                let (reference, length) = {
                    let heap = ctx.heap();
                    let reference = heap
                        .heap
                        .import_reference(value)
                        .map_err(|_| STATUS_INVALID_ROOT)?;
                    let length = heap
                        .heap
                        .bytes(reference)
                        .map_err(|_| STATUS_INVALID_ROOT)?
                        .len();
                    (reference, length)
                };
                copy_bytes_range(ctx, reference, 0, length, &mut buffer)?;
            }
            _ => return Err(STATUS_INVALID_CONTROL),
        }
    }
    ctx.commit_buffer(buffer)
}

pub(super) fn bytes_slice_or_concat(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    if operation == HeapOp::BytesSlice {
        let (source, start, len) = {
            let heap = ctx.heap();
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
        let heap = ctx.heap_mut();
        if !heap.has_byte_undos_for(source)
            && let Some(view) = heap.heap.try_byte_view(source, start, len)
        {
            return ctx.commit_buffer(view);
        }
        let mut buffer = ctx.acquire_buffer(len)?;
        copy_bytes_range(ctx, source, start, len, &mut buffer)?;
        return ctx.commit_buffer(buffer);
    }
    let (left, left_len, right, right_len, total_len) = {
        let heap = ctx.heap();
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
            .ok_or(STATUS_INVALID_BYTES)?;
        if total_len > crate::heap::MAX_BYTES {
            ctx.record_limit(
                "concat_bytes",
                crate::LimitKind::ValueBytes,
                total_len as u64,
                crate::heap::MAX_BYTES as u64,
                None,
            );
            return Err(STATUS_INVALID_BYTES);
        }
        (left, left_len, right, right_len, total_len)
    };
    if left_len == 0 || right_len == 0 {
        let source = if left_len == 0 { right } else { left };
        let heap = ctx.heap_mut();
        if !heap.has_byte_undos_for(source)
            && let Some(view) = heap.heap.try_byte_view(source, 0, total_len)
        {
            return ctx.commit_buffer(view);
        }
    }
    let mut buffer = ctx.acquire_buffer(total_len)?;
    copy_bytes_range(ctx, left, 0, left_len, &mut buffer)?;
    copy_bytes_range(ctx, right, 0, right_len, &mut buffer)?;
    ctx.commit_buffer(buffer)
}

/// Allocates a managed `bytes` value from a hostcall byte slice.
///
/// # Safety
/// `context.heap_data` (when non-null) must point to the active actor's valid
/// `AotHeap` and `context.roots` must be null or a valid `ShadowFrame` chain.
pub(crate) unsafe fn allocate_host_bytes(
    context: &mut ScalarContext,
    bytes: &[u8],
) -> Result<u64, u32> {
    if context.heap_data.is_null() {
        return Err(STATUS_INVALID_CONTROL);
    }
    // SAFETY: `context.heap_data` is non-null and exclusively owned for this call.
    unsafe { AotHeap::sync_from_context_ptr(context) };
    // SAFETY: Validated non-null `heap_data` and forwarded caller preconditions.
    let result = unsafe { HeapContext::new(context) }.and_then(|mut ctx| {
        let mut buffer = ctx.acquire_buffer(bytes.len())?;
        buffer.as_mut_vec().extend_from_slice(bytes);
        ctx.commit_buffer(buffer)
    });
    // SAFETY: Re-syncs cached inline-allocation pointers after managed allocation.
    unsafe { AotHeap::sync_to_context_ptr(context) };
    result
}
