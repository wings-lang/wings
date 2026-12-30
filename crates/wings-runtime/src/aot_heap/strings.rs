//! Managed `str` and literal-loading heap operations with chunked UTF-8
//! validation and budgeted equality checks.

use wings_abi::HeapOp;

use super::context::HeapContext;
use super::format::format_f64;
use super::*;

#[inline]
pub(super) fn utf8_chunk_chars(chunk: &[u8], has_more: bool) -> Result<(&str, usize), u32> {
    if chunk.is_ascii() {
        // SAFETY: ASCII bytes (< 0x80) are always valid UTF-8 and 1 char per byte.
        let text = unsafe { std::str::from_utf8_unchecked(chunk) };
        return Ok((text, chunk.len()));
    }
    let valid = match std::str::from_utf8(chunk) {
        Ok(text) => text,
        Err(error) if error.error_len().is_none() && has_more => {
            std::str::from_utf8(&chunk[..error.valid_up_to()])
                .map_err(|_| wings_abi::STATUS_INVALID_STRING)?
        }
        Err(_) => return Err(wings_abi::STATUS_INVALID_STRING),
    };
    Ok((valid, valid.chars().count()))
}

#[inline]
pub(super) fn count_utf8_slice(bytes: &[u8]) -> Option<usize> {
    if bytes.is_ascii() {
        Some(bytes.len())
    } else {
        std::str::from_utf8(bytes).ok().map(|s| s.chars().count())
    }
}

fn validate_utf8_bytes_count(ctx: &mut HeapContext<'_>, reference: HeapRef) -> Result<usize, u32> {
    let mut offset = 0;
    let mut count = 0usize;
    loop {
        ctx.checkpoint(true)?;
        let data = ctx
            .heap()
            .heap
            .bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if offset == data.len() {
            return Ok(count);
        }
        let end = (offset + 256).min(data.len());
        let (valid, chars) = utf8_chunk_chars(&data[offset..end], end < data.len())?;
        count += chars;
        offset += valid.len();
    }
}

fn string_byte_range(
    ctx: &mut HeapContext<'_>,
    reference: HeapRef,
    start: usize,
    end: usize,
) -> Result<(usize, usize), u32> {
    {
        let (data, total_chars) = ctx
            .heap()
            .heap
            .string_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if start > end || end > total_chars {
            return Err(wings_abi::STATUS_INVALID_STRING_INDEX);
        }
        if total_chars == data.len() {
            ctx.checkpoint(true)?;
            return Ok((start, end));
        }
    }
    let mut byte_offset = 0;
    let mut scalar_index = 0;
    let mut start_offset = (start == 0).then_some(0);
    let mut end_offset = (end == 0).then_some(0);
    loop {
        ctx.checkpoint(true)?;
        let (chunk_bytes, found_start, found_end, total_bytes) = {
            let data = ctx
                .heap()
                .heap
                .string_bytes(reference)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if byte_offset == data.len() {
                (0, None, None, data.len())
            } else {
                let chunk_end = (byte_offset + 256).min(data.len());
                let chunk = &data[byte_offset..chunk_end];
                if chunk.is_ascii() {
                    let next_scalar = scalar_index + chunk.len();
                    let fs = (start >= scalar_index && start <= next_scalar)
                        .then(|| byte_offset + (start - scalar_index));
                    let fe = (end >= scalar_index && end <= next_scalar)
                        .then(|| byte_offset + (end - scalar_index));
                    scalar_index = next_scalar;
                    (chunk.len(), fs, fe, data.len())
                } else {
                    let (text, _) = utf8_chunk_chars(chunk, chunk_end < data.len())?;
                    let mut found_start = None;
                    let mut found_end = None;
                    for (offset, character) in text.char_indices() {
                        if scalar_index == start {
                            found_start = Some(byte_offset + offset);
                        }
                        if scalar_index == end {
                            found_end = Some(byte_offset + offset);
                        }
                        scalar_index += 1;
                        let next_offset = byte_offset + offset + character.len_utf8();
                        if scalar_index == start {
                            found_start = Some(next_offset);
                        }
                        if scalar_index == end {
                            found_end = Some(next_offset);
                        }
                    }
                    (text.len(), found_start, found_end, data.len())
                }
            }
        };
        if let Some(offset) = found_start {
            start_offset = Some(offset);
        }
        if let Some(offset) = found_end {
            end_offset = Some(offset);
        }
        if let (Some(start), Some(end)) = (start_offset, end_offset) {
            return Ok((start, end));
        }
        if byte_offset == total_bytes {
            if scalar_index == start {
                start_offset = Some(total_bytes);
            }
            if scalar_index == end {
                end_offset = Some(total_bytes);
            }
            return match (start_offset, end_offset) {
                (Some(start), Some(end)) => Ok((start, end)),
                _ => Err(wings_abi::STATUS_INVALID_STRING_INDEX),
            };
        }
        byte_offset += chunk_bytes;
    }
}

fn string_at(ctx: &mut HeapContext<'_>, reference: HeapRef, index: usize) -> Result<u64, u32> {
    let is_ascii = {
        let (data, total_chars) = ctx
            .heap()
            .heap
            .string_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if index >= total_chars {
            return Err(wings_abi::STATUS_INVALID_STRING_INDEX);
        }
        total_chars == data.len()
    };
    if is_ascii {
        ctx.checkpoint(true)?;
        let data = ctx
            .heap()
            .heap
            .string_bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        return Ok(u64::from(data[index]));
    }
    let end = index
        .checked_add(1)
        .ok_or(wings_abi::STATUS_INVALID_STRING_INDEX)?;
    let (start, end) = string_byte_range(ctx, reference, index, end)?;
    let data = ctx
        .heap()
        .heap
        .string_bytes(reference)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let text =
        std::str::from_utf8(&data[start..end]).map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
    Ok(text.chars().next().ok_or(wings_abi::STATUS_INVALID_ROOT)? as u32 as u64)
}

pub(super) fn trim_string(
    ctx: &mut HeapContext<'_>,
    mode: wings_stdlib::Runtime,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_stdlib::Runtime::{TrimEnd, TrimStart};
    let source = ctx
        .heap()
        .heap
        .import_reference(arguments[0] as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let length = ctx
        .heap()
        .heap
        .string_view(source)
        .map_err(|_| STATUS_INVALID_ROOT)?
        .0
        .len();
    let mut scan = wings_stdlib::text::Trim::default();
    let mut offset = 0;
    while offset < length {
        ctx.checkpoint(true)?;
        let data = ctx
            .heap()
            .heap
            .string_bytes(source)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let end = (offset + 256).min(data.len());
        let (chunk, _) = utf8_chunk_chars(&data[offset..end], end < data.len())?;
        scan.push(chunk);
        offset += chunk.len();
    }
    let (range, scalars) = match mode {
        TrimStart => scan.finish_start(),
        TrimEnd => scan.finish_end(),
        _ => scan.finish(),
    };
    copy_string_ranges(
        ctx,
        [Some(source), None],
        [(range.start, range.len()), (0, 0)],
        false,
        false,
        scalars,
    )
}

fn copy_string_ranges(
    ctx: &mut HeapContext<'_>,
    sources: [Option<HeapRef>; 2],
    ranges: [(usize, usize); 2],
    from_bytes: bool,
    as_bytes: bool,
    result_chars: usize,
) -> Result<u64, u32> {
    let length = ranges[0]
        .1
        .checked_add(ranges[1].1)
        .filter(|length| *length <= crate::heap::MAX_BYTES)
        .ok_or(wings_abi::STATUS_INVALID_STRING)?;
    let mut buffer = ctx.acquire_buffer(length)?;
    for (reference, (source_offset, length)) in sources.into_iter().zip(ranges) {
        if let Some(reference) = reference {
            let mut chunk_offset = 0;
            while chunk_offset < length {
                let batch_chunks = ctx.checkpoint_batch((length - chunk_offset).div_ceil(256))?;
                let end = chunk_offset
                    .saturating_add(batch_chunks.saturating_mul(256))
                    .min(length);
                let heap = ctx.heap();
                let data = if from_bytes {
                    heap.heap.bytes(reference)
                } else {
                    heap.heap.string_bytes(reference)
                }
                .map_err(|_| STATUS_INVALID_ROOT)?;
                buffer
                    .as_mut_vec()
                    .extend_from_slice(&data[source_offset + chunk_offset..source_offset + end]);
                chunk_offset = end;
            }
        }
    }
    if as_bytes {
        ctx.commit_buffer(buffer)
    } else {
        ctx.commit_string(buffer, result_chars)
    }
}

pub(super) fn string_call(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_abi::STATUS_INVALID_STRING_INDEX;
    let from_bytes = operation == HeapOp::StringFromBytes;
    let source = ctx
        .heap()
        .heap
        .import_reference(arguments[0] as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    if operation == HeapOp::StringLen {
        let heap = ctx.heap();
        // Same contract as the byte reads: codegen serves `StringLen` inline
        // without published roots, so this path must never allocate (the only
        // GC trigger) or checkpoint.
        let allocated_before = heap.heap.stats().allocated;
        let char_len = heap
            .heap
            .string_char_len(source)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
        return Ok(char_len as u64);
    }
    if operation == HeapOp::StringAt {
        let index = usize::try_from(arguments[1]).map_err(|_| STATUS_INVALID_STRING_INDEX)?;
        return string_at(ctx, source, index);
    }
    let mut sources = [Some(source), None];
    let mut ranges = [(0, 0); 2];
    let mut char_counts = [0usize; 2];
    if from_bytes {
        char_counts[0] = validate_utf8_bytes_count(ctx, source)?;
    }
    if operation == HeapOp::ConcatStrings {
        sources[1] = Some(
            ctx.heap()
                .heap
                .import_reference(arguments[1] as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?,
        );
    }
    {
        let heap = ctx.heap();
        for (index, reference) in sources.iter().enumerate() {
            if let Some(reference) = reference {
                let len = if from_bytes {
                    heap.heap
                        .bytes(*reference)
                        .map_err(|_| STATUS_INVALID_ROOT)?
                        .len()
                } else {
                    let (bytes, chars) = heap
                        .heap
                        .string_view(*reference)
                        .map_err(|_| STATUS_INVALID_ROOT)?;
                    char_counts[index] = chars;
                    bytes.len()
                };
                ranges[index] = (0, len);
            }
        }
    }
    let mut result_chars = char_counts[0].saturating_add(char_counts[1]);
    if operation == HeapOp::StringSlice {
        let start = usize::try_from(arguments[1]).map_err(|_| STATUS_INVALID_STRING_INDEX)?;
        let slice_chars = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_STRING_INDEX)?;
        let end = start
            .checked_add(slice_chars)
            .ok_or(STATUS_INVALID_STRING_INDEX)?;
        let (byte_start, byte_end) = string_byte_range(ctx, source, start, end)?;
        ranges[0] = (byte_start, byte_end - byte_start);
        result_chars = slice_chars;
    }
    copy_string_ranges(
        ctx,
        sources,
        ranges,
        from_bytes,
        operation == HeapOp::StringBytes,
        result_chars,
    )
}

/// Allocates a managed `str` from a compiled read-only literal `(ptr, len)`.
///
/// # Safety
/// `arguments[0]` (when non-zero) must point to at least `arguments[1]`
/// immutable static bytes that remain valid for the duration of this call.
pub(super) unsafe fn string_literal(
    ctx: &mut HeapContext<'_>,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let length = usize::try_from(arguments[1])
        .ok()
        .filter(|length| *length <= crate::heap::MAX_LITERAL_BYTES)
        .ok_or(wings_abi::STATUS_INVALID_STRING)?;
    if arguments[0] == 0 {
        return Err(wings_abi::STATUS_INVALID_STRING);
    }
    // SAFETY: Caller guarantees `arguments[0]` points to `length` immutable bytes.
    let data = unsafe { std::slice::from_raw_parts(arguments[0] as usize as *const u8, length) };
    ctx.allocate_string_slice(data)
}

pub(super) fn format_i64_decimal(value: i64, out: &mut [u8; 24]) -> &[u8] {
    let negative = value < 0;
    let mut magnitude = value.unsigned_abs();
    let mut cursor = out.len();
    loop {
        cursor -= 1;
        out[cursor] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if negative {
        cursor -= 1;
        out[cursor] = b'-';
    }
    &out[cursor..]
}

/// Allocates a managed `bytes` value from a compiled read-only literal `(ptr, len)`.
///
/// # Safety
/// `arguments[0]` (when non-zero) must point to at least `arguments[1]`
/// immutable static bytes that remain valid for the duration of this call.
pub(super) unsafe fn bytes_literal(
    ctx: &mut HeapContext<'_>,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let length = usize::try_from(arguments[1])
        .ok()
        .filter(|length| *length <= crate::heap::MAX_LITERAL_BYTES)
        .ok_or(wings_abi::STATUS_INVALID_BYTES)?;
    if arguments[0] == 0 {
        return Err(wings_abi::STATUS_INVALID_BYTES);
    }
    // SAFETY: Caller guarantees `arguments[0]` points to `length` immutable bytes.
    let data = unsafe { std::slice::from_raw_parts(arguments[0] as usize as *const u8, length) };
    let mut buffer = ctx.acquire_buffer(length)?;
    let mut offset = 0;
    while offset < length {
        let batch_chunks = ctx.checkpoint_batch((length - offset).div_ceil(256))?;
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(length);
        buffer.as_mut_vec().extend_from_slice(&data[offset..end]);
        offset = end;
    }
    ctx.commit_buffer(buffer)
}

pub(super) fn equal_strings(ctx: &mut HeapContext<'_>, arguments: [i64; 3]) -> Result<u64, u32> {
    let (left, right, left_meta, right_meta, same_ptr) = {
        let heap = ctx.heap();
        let left = heap
            .heap
            .import_reference(arguments[0] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let right = heap
            .heap
            .import_reference(arguments[1] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (left_bytes, left_chars) = heap
            .heap
            .string_view(left)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (right_bytes, right_chars) = heap
            .heap
            .string_view(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        (
            left,
            right,
            (left_bytes.len(), left_chars),
            (right_bytes.len(), right_chars),
            std::ptr::eq(left_bytes.as_ptr(), right_bytes.as_ptr()),
        )
    };
    ctx.checkpoint(true)?;
    if left_meta != right_meta {
        return Ok(0);
    }
    let length = left_meta.0;
    if left == right || length == 0 || same_ptr {
        return Ok(1);
    }
    let mut start = 0;
    while start < length {
        let batch_chunks = ctx.checkpoint_batch((length - start).div_ceil(256))?;
        let heap = ctx.heap();
        let first = heap
            .heap
            .string_bytes(left)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let second = heap
            .heap
            .string_bytes(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let end = start
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(length);
        if first[start..end] != second[start..end] {
            return Ok(0);
        }
        start = end;
    }
    Ok(1)
}

/// Converts a scalar to a freshly allocated short string: decimal integers,
/// `true`/`false`, or the canonical float rendering.
pub(super) fn scalar_to_string(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    argument: u64,
) -> Result<u64, u32> {
    if matches!(operation, HeapOp::IntToString | HeapOp::BoolToString) {
        let mut decimal = [0u8; 24];
        let text: &[u8] = if operation == HeapOp::IntToString {
            format_i64_decimal(argument as i64, &mut decimal)
        } else {
            match argument {
                0 => b"false",
                1 => b"true",
                _ => return Err(STATUS_INVALID_ROOT),
            }
        };
        return ctx.allocate_string_slice(text);
    }
    let mut rendered = [0u8; 40];
    let text = format_f64(f64::from_bits(argument), &mut rendered);
    ctx.allocate_string_slice(text)
}

#[cfg(test)]
mod tests {
    use super::{count_utf8_slice, format_i64_decimal, utf8_chunk_chars};

    #[test]
    fn utf8_chunk_chars_counts_ascii_and_multibyte_text_exactly() {
        let (text, chars) = utf8_chunk_chars(b"hello", false).unwrap();
        assert_eq!(text, "hello");
        assert_eq!(chars, 5);

        let multibyte = "héllo→".as_bytes();
        let (text, chars) = utf8_chunk_chars(multibyte, false).unwrap();
        assert_eq!(text, "héllo→");
        assert_eq!(chars, 6);
    }

    #[test]
    fn utf8_chunk_chars_tolerates_truncated_trailer_only_when_more_chunks_follow() {
        // Split "héllo" inside the two-byte `é` (0xC3 0xA9): the leading byte
        // is an incomplete sequence at the chunk end.
        let truncated = &[b'h', 0xC3];
        let (text, chars) = utf8_chunk_chars(truncated, true).unwrap();
        assert_eq!(text, "h");
        assert_eq!(chars, 1);
        // Without a following chunk the same bytes are invalid input.
        assert_eq!(
            utf8_chunk_chars(truncated, false).unwrap_err(),
            wings_abi::STATUS_INVALID_STRING
        );

        // A truncated sequence mid-chunk is never valid, continuation or not.
        let interrupted = &[b'h', 0xC3, b'x'];
        assert!(utf8_chunk_chars(interrupted, true).is_err());
        assert!(utf8_chunk_chars(interrupted, false).is_err());

        // A chunk boundary aligned exactly on a character edge counts fully.
        let exact = "hé".as_bytes();
        let (text, chars) = utf8_chunk_chars(exact, true).unwrap();
        assert_eq!(text, "hé");
        assert_eq!(chars, 2);
    }

    #[test]
    fn count_utf8_slice_counts_scalars_or_rejects_invalid_bytes() {
        assert_eq!(count_utf8_slice(b""), Some(0));
        assert_eq!(count_utf8_slice(b"abc"), Some(3));
        assert_eq!(count_utf8_slice("héllo→".as_bytes()), Some(6));
        assert_eq!(count_utf8_slice(&[0xFF, 0xFE]), None);
        assert_eq!(count_utf8_slice(&[b'a', 0xC3]), None);
    }

    #[test]
    fn format_i64_decimal_renders_zero_signs_and_extremes() {
        let mut out = [0u8; 24];
        assert_eq!(format_i64_decimal(0, &mut out), b"0");
        assert_eq!(format_i64_decimal(7, &mut out), b"7");
        assert_eq!(format_i64_decimal(1234567890, &mut out), b"1234567890");
        assert_eq!(format_i64_decimal(-1, &mut out), b"-1");
        assert_eq!(format_i64_decimal(-987, &mut out), b"-987");
        assert_eq!(
            format_i64_decimal(i64::MAX, &mut out),
            b"9223372036854775807"
        );
        // `unsigned_abs` keeps the minimum value renderable without overflow.
        assert_eq!(
            format_i64_decimal(i64::MIN, &mut out),
            b"-9223372036854775808"
        );
    }
}
