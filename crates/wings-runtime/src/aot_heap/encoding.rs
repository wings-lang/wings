use super::json_ops::{OptPayload, write_opt};
use super::ops::{acquire_managed_buffer, heap_ref};
use super::*;
use crate::execution::runtime_checkpoint;
use crate::heap::MAX_BYTES;
use wings_abi::STATUS_INVALID_STRING;
use wings_stdlib::Runtime;
use wings_stdlib::search::{Matches, Scan};

fn reference(heap: &AotHeap, word: i64) -> Result<HeapRef, u32> {
    heap.heap
        .import_reference(word as u64)
        .map_err(|_| STATUS_INVALID_ROOT)
}

fn matches_bytes(
    context: &mut ScalarContext,
    function: Runtime,
    source: HeapRef,
    pattern: HeapRef,
) -> Result<u64, u32> {
    if matches!(function, Runtime::BytesStarts | Runtime::BytesEnds) {
        let mut offset = 0usize;
        loop {
            runtime_checkpoint(context, true)?;
            let heap = unsafe { heap_ref(context.heap_data.cast()) };
            let input = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
            let pat = heap.heap.bytes(pattern).map_err(|_| STATUS_INVALID_ROOT)?;
            if pat.is_empty() {
                return Ok(1);
            }
            if pat.len() > input.len() {
                return Ok(0);
            }
            let base = if function == Runtime::BytesStarts {
                0
            } else {
                input.len() - pat.len()
            };
            let end = (offset + 256).min(pat.len());
            if input[base + offset..base + end] != pat[offset..end] {
                return Ok(0);
            }
            offset = end;
            if offset == pat.len() {
                return Ok(1);
            }
        }
    }
    let mut scan = Matches::default();
    loop {
        runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(context.heap_data.cast()) };
        let input = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
        let pattern = heap.heap.bytes(pattern).map_err(|_| STATUS_INVALID_ROOT)?;
        if pattern.is_empty() {
            return Ok(1);
        }
        if pattern.len() > input.len() {
            return Ok(0);
        }
        match scan.advance(input, pattern) {
            Scan::Found(_) => return Ok(1),
            Scan::Done => return Ok(0),
            Scan::Pending => {}
        }
    }
}

fn bytes_index_of(
    context: &mut ScalarContext,
    source: HeapRef,
    pattern: HeapRef,
    schema: i64,
) -> Result<u64, u32> {
    let heap = unsafe { heap_ref(context.heap_data.cast()) };
    let schema_idx = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    if !heap.named_layouts().get(schema_idx).is_some_and(|layout| {
        layout.count == 2
            && layout.types[0] == wings_abi::ValueType::Bool
            && layout.types[1] == wings_abi::ValueType::Int
    }) {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut scan = Matches::default();
    let found = loop {
        runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(context.heap_data.cast()) };
        let input = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
        let pat = heap.heap.bytes(pattern).map_err(|_| STATUS_INVALID_ROOT)?;
        if pat.is_empty() {
            break Some(0usize);
        }
        if pat.len() > input.len() {
            break None;
        }
        match scan.advance(input, pat) {
            Scan::Found(offset) => break Some(offset),
            Scan::Done => break None,
            Scan::Pending => {}
        }
    };
    unsafe { write_opt(context, schema, found.map(|i| OptPayload::Scalar(i as i64))) }
}

fn bytes_try_to_str(context: &mut ScalarContext, source: HeapRef, schema: i64) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_ref(pointer) };
    let schema_idx = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    if !heap.named_layouts().get(schema_idx).is_some_and(|layout| {
        layout.count == 2
            && layout.types[0] == wings_abi::ValueType::Bool
            && layout.types[1] == wings_abi::ValueType::StringRef
    }) {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut offset = 0usize;
    let mut scalars = 0usize;
    let total_len = loop {
        runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
        let data = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
        if offset == data.len() {
            break data.len();
        }
        let end = (offset + 256).min(data.len());
        match super::strings::utf8_chunk_chars(&data[offset..end], end < data.len()) {
            Ok((valid, chars)) => {
                scalars += chars;
                offset += valid.len();
            }
            Err(STATUS_INVALID_STRING) => {
                return unsafe { write_opt(context, schema, None) };
            }
            Err(other) => return Err(other),
        }
    };
    if total_len > MAX_BYTES {
        return Err(STATUS_INVALID_STRING);
    }
    let mut buffer = unsafe { acquire_managed_buffer(context, total_len) }?;
    let mut copied = 0usize;
    while copied < total_len {
        let batch_chunks = crate::execution::runtime_checkpoint_batch(
            context,
            (total_len - copied).div_ceil(256),
        )?;
        let end = copied
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(total_len);
        let heap = unsafe { heap_ref(pointer) };
        let data = heap.heap.bytes(source).map_err(|_| STATUS_INVALID_ROOT)?;
        buffer.as_mut_vec().extend_from_slice(&data[copied..end]);
        copied = end;
    }
    let encoded = unsafe { super::strings::commit_string(context, buffer, scalars) }?;
    let value = reference(unsafe { heap_ref(pointer) }, encoded as i64)?;
    unsafe { write_opt(context, schema, Some(OptPayload::String(value))) }
}

fn transcode(
    context: &mut ScalarContext,
    function: Runtime,
    source: HeapRef,
    decode: bool,
    mut emit: impl FnMut(&[u8]),
) -> Result<Option<usize>, u32> {
    let mut offset = 0;
    let mut len = 0;
    loop {
        runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(context.heap_data.cast()) };
        let data = if decode {
            heap.heap.string_bytes(source)
        } else {
            heap.heap.bytes(source)
        }
        .map_err(|_| STATUS_INVALID_ROOT)?;
        let input = data.get(offset..).ok_or(STATUS_INVALID_ROOT)?;
        let Some(used) = wings_stdlib::encoding::chunk(function, input, |part| {
            len += part.len();
            emit(part);
        }) else {
            return Ok(None);
        };
        if len > MAX_BYTES {
            return Err(STATUS_INVALID_STRING);
        }
        offset += used;
        if offset == data.len() {
            return Ok(Some(len));
        }
    }
}

pub(super) unsafe fn call(
    context: &mut ScalarContext,
    function: Runtime,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast();
    let heap = unsafe { heap_ref(pointer) };
    let source = reference(heap, arguments[0])?;
    if matches!(
        function,
        Runtime::BytesContains | Runtime::BytesStarts | Runtime::BytesEnds
    ) {
        return matches_bytes(context, function, source, reference(heap, arguments[1])?);
    }
    if function == Runtime::BytesIndexOf {
        return bytes_index_of(
            context,
            source,
            reference(heap, arguments[1])?,
            arguments[2],
        );
    }
    if function == Runtime::BytesTryToStr {
        return bytes_try_to_str(context, source, arguments[2]);
    }
    let decode = matches!(
        function,
        Runtime::FromHex | Runtime::FromBase64 | Runtime::FromUrl
    );
    if decode {
        let schema = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_ROOT)?;
        if !heap.named_layouts().get(schema).is_some_and(|layout| {
            layout.count == 2
                && layout.types[0] == wings_abi::ValueType::Bool
                && layout.types[1] == wings_abi::ValueType::BytesRef
        }) {
            return Err(STATUS_INVALID_ROOT);
        }
    }
    let len = if !decode {
        let input_len = unsafe { heap_ref(pointer) }
            .heap
            .bytes(source)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        if let Some(exact) = wings_stdlib::encoding::exact_encoded_len(function, input_len) {
            runtime_checkpoint(context, true)?;
            if exact > MAX_BYTES {
                return Err(STATUS_INVALID_STRING);
            }
            exact
        } else {
            let Some(len) = transcode(context, function, source, false, |_| {})? else {
                return Err(STATUS_INVALID_ROOT);
            };
            len
        }
    } else {
        let Some(len) = transcode(context, function, source, true, |_| {})? else {
            return unsafe { write_opt(context, arguments[2], None) };
        };
        len
    };
    let mut buffer = unsafe { acquire_managed_buffer(context, len) }?;
    let actual = transcode(context, function, source, decode, |part| {
        buffer.as_mut_vec().extend_from_slice(part)
    })?;
    if actual != Some(len) {
        return Err(STATUS_INVALID_ROOT);
    }
    if !decode {
        return unsafe { super::strings::commit_string(context, buffer, len) };
    }
    let encoded = unsafe { super::bytes_ops::commit_buffer(context, pointer, buffer) }?;
    let value = reference(unsafe { heap_ref(pointer) }, encoded as i64)?;
    unsafe { write_opt(context, arguments[2], Some(OptPayload::Bytes(value))) }
}
