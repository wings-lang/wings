//! Managed byte search, UTF-8 decoding, and hex/base64/URL transcoding over `HeapContext`.

use super::context::HeapContext;
use super::json_ops::{OptPayload, write_opt};
use super::*;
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
    ctx: &mut HeapContext<'_>,
    function: Runtime,
    source: HeapRef,
    pattern: HeapRef,
) -> Result<u64, u32> {
    if matches!(function, Runtime::BytesStarts | Runtime::BytesEnds) {
        let mut offset = 0usize;
        loop {
            ctx.checkpoint(true)?;
            let heap = ctx.heap();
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
        ctx.checkpoint(true)?;
        let heap = ctx.heap();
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
    ctx: &mut HeapContext<'_>,
    source: HeapRef,
    pattern: HeapRef,
    schema: i64,
) -> Result<u64, u32> {
    let schema_idx = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    if !ctx
        .heap()
        .named_layouts()
        .get(schema_idx)
        .is_some_and(|layout| {
            layout.count == 2
                && layout.types[0] == wings_abi::ValueType::Bool
                && layout.types[1] == wings_abi::ValueType::Int
        })
    {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut scan = Matches::default();
    let found = loop {
        ctx.checkpoint(true)?;
        let heap = ctx.heap();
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
    write_opt(ctx, schema, found.map(|i| OptPayload::Scalar(i as i64)))
}

fn bytes_try_to_str(ctx: &mut HeapContext<'_>, source: HeapRef, schema: i64) -> Result<u64, u32> {
    let schema_idx = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    if !ctx
        .heap()
        .named_layouts()
        .get(schema_idx)
        .is_some_and(|layout| {
            layout.count == 2
                && layout.types[0] == wings_abi::ValueType::Bool
                && layout.types[1] == wings_abi::ValueType::StringRef
        })
    {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut offset = 0usize;
    let mut scalars = 0usize;
    let total_len = loop {
        ctx.checkpoint(true)?;
        let data = ctx
            .heap()
            .heap
            .bytes(source)
            .map_err(|_| STATUS_INVALID_ROOT)?;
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
                return write_opt(ctx, schema, None);
            }
            Err(other) => return Err(other),
        }
    };
    if total_len > MAX_BYTES {
        return Err(STATUS_INVALID_STRING);
    }
    let mut buffer = ctx.acquire_buffer(total_len)?;
    let mut copied = 0usize;
    while copied < total_len {
        let batch_chunks = ctx.checkpoint_byte_batch(total_len - copied)?;
        let end = copied
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(total_len);
        let data = ctx
            .heap()
            .heap
            .bytes(source)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        buffer.as_mut_vec().extend_from_slice(&data[copied..end]);
        copied = end;
    }
    let encoded = ctx.commit_string(buffer, scalars)?;
    let value = reference(ctx.heap(), encoded as i64)?;
    write_opt(ctx, schema, Some(OptPayload::String(value)))
}

fn transcode(
    ctx: &mut HeapContext<'_>,
    function: Runtime,
    source: HeapRef,
    decode: bool,
    mut emit: impl FnMut(&[u8]),
) -> Result<Option<usize>, u32> {
    let mut offset = 0;
    let mut len = 0;
    loop {
        ctx.checkpoint(true)?;
        let heap = ctx.heap();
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

pub(super) fn call(
    ctx: &mut HeapContext<'_>,
    function: Runtime,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let source = reference(ctx.heap(), arguments[0])?;
    if matches!(
        function,
        Runtime::BytesContains | Runtime::BytesStarts | Runtime::BytesEnds
    ) {
        let pat = reference(ctx.heap(), arguments[1])?;
        return matches_bytes(ctx, function, source, pat);
    }
    if function == Runtime::BytesIndexOf {
        let pat = reference(ctx.heap(), arguments[1])?;
        return bytes_index_of(ctx, source, pat, arguments[2]);
    }
    if function == Runtime::BytesTryToStr {
        return bytes_try_to_str(ctx, source, arguments[2]);
    }
    let decode = matches!(
        function,
        Runtime::FromHex | Runtime::FromBase64 | Runtime::FromBase64Url | Runtime::FromUrl
    );
    if decode {
        let schema = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_ROOT)?;
        if !ctx
            .heap()
            .named_layouts()
            .get(schema)
            .is_some_and(|layout| {
                layout.count == 2
                    && layout.types[0] == wings_abi::ValueType::Bool
                    && layout.types[1] == wings_abi::ValueType::BytesRef
            })
        {
            return Err(STATUS_INVALID_ROOT);
        }
    }
    let len = if !decode {
        let input_len = ctx
            .heap()
            .heap
            .bytes(source)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        if let Some(exact) = wings_stdlib::encoding::exact_encoded_len(function, input_len) {
            ctx.checkpoint(true)?;
            if exact > MAX_BYTES {
                return Err(STATUS_INVALID_STRING);
            }
            exact
        } else {
            let Some(len) = transcode(ctx, function, source, false, |_| {})? else {
                return Err(STATUS_INVALID_ROOT);
            };
            len
        }
    } else {
        let Some(len) = transcode(ctx, function, source, true, |_| {})? else {
            return write_opt(ctx, arguments[2], None);
        };
        len
    };
    let mut buffer = ctx.acquire_buffer(len)?;
    let actual = transcode(ctx, function, source, decode, |part| {
        buffer.as_mut_vec().extend_from_slice(part)
    })?;
    if actual != Some(len) {
        return Err(STATUS_INVALID_ROOT);
    }
    if !decode {
        return ctx.commit_string(buffer, len);
    }
    let encoded = ctx.commit_buffer(buffer)?;
    let value = reference(ctx.heap(), encoded as i64)?;
    write_opt(ctx, arguments[2], Some(OptPayload::Bytes(value)))
}
