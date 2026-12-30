//! Multi-piece string interpolation (`HEAP_FORMAT_STRING`) and in-place string
//! concatenation fast paths.

use super::context::HeapContext;
use super::strings::format_i64_decimal;
use super::*;

pub(super) use wings_stdlib::number::format_f64;

#[derive(Clone, Copy)]
enum ResolvedPiece {
    Empty,
    Literal {
        offset: usize,
        byte_len: usize,
    },
    String {
        reference: HeapRef,
        byte_len: usize,
        char_len: usize,
    },
    Scalar {
        slot_idx: u8,
        byte_len: u8,
    },
}

pub(super) fn try_concat_in_place(
    ctx: &mut HeapContext<'_>,
    arguments: [i64; 3],
) -> Result<Option<u64>, u32> {
    let (left, right, right_len, right_chars) = {
        let heap = ctx.heap();
        let left = heap
            .heap
            .import_reference(arguments[0] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let right = heap
            .heap
            .import_reference(arguments[1] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (left_bytes, _) = heap
            .heap
            .string_view(left)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (right_bytes, right_chars) = heap
            .heap
            .string_view(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if left_bytes
            .len()
            .checked_add(right_bytes.len())
            .is_none_or(|n| n > crate::heap::MAX_BYTES)
        {
            return Err(wings_abi::STATUS_INVALID_STRING);
        }
        if left == right
            || heap.committed_ref() == Some(left)
            || !heap.heap.can_append_string_in_place(left)
        {
            return Ok(None);
        }
        (left, right, right_bytes.len(), right_chars)
    };
    if right_len == 0 {
        ctx.checkpoint(true)?;
        return Ok(Some(left.encoded()));
    }
    let mut stack_tmp = [0u8; 512];
    let mut heap_tmp: Vec<u8> = Vec::new();
    let _heap_tmp_charge: Option<crate::Reservation>;
    let append_slice: &[u8] = if right_len <= stack_tmp.len() {
        let mut rem_chunks = right_len.div_ceil(256);
        while rem_chunks > 0 {
            let granted =
                ctx.checkpoint_batch(rem_chunks.min(crate::heap::BYTE_WORK_CHUNK_STEPS))?;
            rem_chunks = rem_chunks.saturating_sub(granted);
        }
        let right_bytes = ctx
            .heap()
            .heap
            .string_bytes(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        stack_tmp[..right_len].copy_from_slice(right_bytes);
        _heap_tmp_charge = None;
        &stack_tmp[..right_len]
    } else {
        let Ok(charge) = ctx.heap().account().reserve_bytes(right_len as u64) else {
            return Ok(None);
        };
        if heap_tmp.try_reserve_exact(right_len).is_err() {
            return Ok(None);
        }
        _heap_tmp_charge = Some(charge);
        let mut copied = 0usize;
        while copied < right_len {
            let granted = ctx.checkpoint_byte_batch(right_len - copied)?;
            let end = copied
                .saturating_add(granted.saturating_mul(256))
                .min(right_len);
            let right_bytes = ctx
                .heap()
                .heap
                .string_bytes(right)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            heap_tmp.extend_from_slice(&right_bytes[copied..end]);
            copied = end;
        }
        heap_tmp.as_slice()
    };
    match ctx
        .heap_mut()
        .heap
        .try_append_string_in_place(left, append_slice, right_chars)
    {
        Ok(Some(new_ref)) => Ok(Some(new_ref.encoded())),
        Ok(None) | Err(_) => Ok(None),
    }
}

/// Renders a compiled `FormatString` scratch descriptor into a managed `str`.
///
/// # Safety
/// `scratch_ptr` (when non-zero) must point to a compiled format scratch block
/// with `[blob_ptr, (blob_len | piece_count << 32), (desc, val) * piece_count]`,
/// and `blob_ptr` (when `blob_len > 0`) must point to `blob_len` immutable bytes.
pub(super) unsafe fn format_string(
    ctx: &mut HeapContext<'_>,
    inplace: bool,
    scratch_ptr: usize,
) -> Result<u64, u32> {
    if scratch_ptr == 0 {
        return Err(STATUS_INVALID_CONTROL);
    }
    let raw = scratch_ptr as *const u64;
    // SAFETY: Compiled format scratch begins with `(blob_ptr, header)` words.
    let (blob_ptr, header) = unsafe { (*raw as usize, *raw.add(1)) };
    let blob_len = (header & 0xFFFF_FFFF) as usize;
    let piece_count = (header >> 32) as usize;
    if !(1..=wings_abi::MAX_FORMAT_PIECES).contains(&piece_count)
        || blob_len > crate::heap::MAX_LITERAL_BYTES
        || (blob_len > 0 && blob_ptr == 0)
    {
        return Err(STATUS_INVALID_CONTROL);
    }
    let blob: &[u8] = if blob_len == 0 {
        &[]
    } else {
        // SAFETY: `blob_ptr` points to `blob_len` static bytes emitted by codegen.
        unsafe { std::slice::from_raw_parts(blob_ptr as *const u8, blob_len) }
    };
    // SAFETY: Scratch holds `piece_count <= MAX_FORMAT_PIECES` `[u64; 2]` pairs after header.
    let raw_pieces =
        unsafe { std::slice::from_raw_parts(raw.add(2).cast::<[u64; 2]>(), piece_count) };
    format_string_pieces(ctx, inplace, blob, raw_pieces)
}

fn format_string_pieces(
    ctx: &mut HeapContext<'_>,
    inplace: bool,
    blob: &[u8],
    raw_pieces: &[[u64; 2]],
) -> Result<u64, u32> {
    let piece_count = raw_pieces.len();
    let mut resolved = [ResolvedPiece::Empty; wings_abi::MAX_FORMAT_PIECES];
    let mut scalar_bufs = [[0u8; 40]; wings_abi::MAX_FORMAT_PIECES];
    let mut total_bytes = 0usize;
    let mut total_chars = 0usize;

    for (idx, &[desc, raw_val]) in raw_pieces.iter().enumerate() {
        let val = raw_val as i64;
        let tag = desc & 0xFF;
        let (piece_bytes, piece_chars, item) = match tag {
            wings_abi::FORMAT_PIECE_LITERAL => {
                let offset = ((desc >> 8) & 0x00FF_FFFF) as usize;
                let len = (desc >> 32) as usize;
                let end = offset
                    .checked_add(len)
                    .filter(|&end| end <= blob.len())
                    .ok_or(wings_abi::STATUS_INVALID_STRING)?;
                let slice = &blob[offset..end];
                let chars = if slice.is_ascii() {
                    len
                } else {
                    std::str::from_utf8(slice)
                        .map_err(|_| wings_abi::STATUS_INVALID_STRING)?
                        .chars()
                        .count()
                };
                (
                    len,
                    chars,
                    ResolvedPiece::Literal {
                        offset,
                        byte_len: len,
                    },
                )
            }
            wings_abi::FORMAT_PIECE_STRING => {
                let heap = ctx.heap();
                let reference = heap
                    .heap
                    .import_reference(val as u64)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                let (bytes, chars) = heap
                    .heap
                    .string_view(reference)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                (
                    bytes.len(),
                    chars,
                    ResolvedPiece::String {
                        reference,
                        byte_len: bytes.len(),
                        char_len: chars,
                    },
                )
            }
            wings_abi::FORMAT_PIECE_INT => {
                let mut decimal = [0u8; 24];
                let len = format_i64_decimal(val, &mut decimal).len();
                scalar_bufs[idx][..len].copy_from_slice(&decimal[24 - len..]);
                (
                    len,
                    len,
                    ResolvedPiece::Scalar {
                        slot_idx: idx as u8,
                        byte_len: len as u8,
                    },
                )
            }
            wings_abi::FORMAT_PIECE_FLOAT => {
                let formatted = format_f64(f64::from_bits(val as u64), &mut scalar_bufs[idx]);
                let len = formatted.len();
                scalar_bufs[idx].copy_within(..len, 0);
                (
                    len,
                    len,
                    ResolvedPiece::Scalar {
                        slot_idx: idx as u8,
                        byte_len: len as u8,
                    },
                )
            }
            wings_abi::FORMAT_PIECE_BOOL => {
                let text: &[u8] = match val {
                    0 => b"false",
                    1 => b"true",
                    _ => return Err(STATUS_INVALID_ROOT),
                };
                scalar_bufs[idx][..text.len()].copy_from_slice(text);
                (
                    text.len(),
                    text.len(),
                    ResolvedPiece::Scalar {
                        slot_idx: idx as u8,
                        byte_len: text.len() as u8,
                    },
                )
            }
            _ => return Err(STATUS_INVALID_CONTROL),
        };
        total_bytes = total_bytes
            .checked_add(piece_bytes)
            .filter(|&total| total <= crate::heap::MAX_BYTES)
            .ok_or(wings_abi::STATUS_INVALID_STRING)?;
        total_chars = total_chars.saturating_add(piece_chars);
        resolved[idx] = item;
    }

    if inplace
        && let ResolvedPiece::String {
            reference: lhs_ref,
            byte_len: lhs_bytes,
            char_len: lhs_chars,
        } = resolved[0]
    {
        let aliased = resolved[1..piece_count]
            .iter()
            .any(|p| matches!(p, ResolvedPiece::String { reference, .. } if *reference == lhs_ref));
        let is_committed = ctx.heap().committed_ref() == Some(lhs_ref);
        if !aliased && !is_committed {
            let append_len = total_bytes - lhs_bytes;
            let append_chars = total_chars - lhs_chars;
            if append_len == 0 {
                ctx.checkpoint(true)?;
                return Ok(lhs_ref.encoded());
            }
            if append_len <= 1024 {
                let mut rem_chunks = append_len.div_ceil(256);
                while rem_chunks > 0 {
                    let granted =
                        ctx.checkpoint_batch(rem_chunks.min(crate::heap::BYTE_WORK_CHUNK_STEPS))?;
                    rem_chunks = rem_chunks.saturating_sub(granted);
                }
                let mut tail_buf = [0u8; 1024];
                let mut cursor = 0usize;
                {
                    let heap_ro = ctx.heap();
                    for item in &resolved[1..piece_count] {
                        match *item {
                            ResolvedPiece::Empty => {}
                            ResolvedPiece::Literal { offset, byte_len } => {
                                tail_buf[cursor..cursor + byte_len]
                                    .copy_from_slice(&blob[offset..offset + byte_len]);
                                cursor += byte_len;
                            }
                            ResolvedPiece::String { reference, .. } => {
                                let src = heap_ro
                                    .heap
                                    .string_bytes(reference)
                                    .map_err(|_| STATUS_INVALID_ROOT)?;
                                tail_buf[cursor..cursor + src.len()].copy_from_slice(src);
                                cursor += src.len();
                            }
                            ResolvedPiece::Scalar { slot_idx, byte_len } => {
                                let len = usize::from(byte_len);
                                tail_buf[cursor..cursor + len]
                                    .copy_from_slice(&scalar_bufs[usize::from(slot_idx)][..len]);
                                cursor += len;
                            }
                        }
                    }
                }
                if let Ok(Some(new_ref)) = ctx.heap_mut().heap.try_append_string_in_place(
                    lhs_ref,
                    &tail_buf[..cursor],
                    append_chars,
                ) {
                    return Ok(new_ref.encoded());
                }
            }
        }
    }

    let mut buffer = ctx.acquire_buffer(total_bytes)?;
    if total_bytes == 0 {
        ctx.checkpoint(true)?;
    }
    for item in &resolved[..piece_count] {
        match *item {
            ResolvedPiece::Empty => {}
            ResolvedPiece::Literal { offset, byte_len } => {
                // Literal slices were already UTF-8 validated during piece
                // resolution above, so copy validated chunks directly.
                let mut pos = 0;
                while pos < byte_len {
                    let granted = ctx.checkpoint_byte_batch(byte_len - pos)?;
                    let end = pos
                        .saturating_add(granted.saturating_mul(256))
                        .min(byte_len);
                    buffer
                        .as_mut_vec()
                        .extend_from_slice(&blob[offset + pos..offset + end]);
                    pos = end;
                }
            }
            ResolvedPiece::String {
                reference,
                byte_len,
                ..
            } => {
                let mut pos = 0;
                while pos < byte_len {
                    let granted = ctx.checkpoint_byte_batch(byte_len - pos)?;
                    let end = pos
                        .saturating_add(granted.saturating_mul(256))
                        .min(byte_len);
                    let src = ctx
                        .heap()
                        .heap
                        .string_bytes(reference)
                        .map_err(|_| STATUS_INVALID_ROOT)?;
                    buffer.as_mut_vec().extend_from_slice(&src[pos..end]);
                    pos = end;
                }
            }
            ResolvedPiece::Scalar { slot_idx, byte_len } => {
                let len = usize::from(byte_len);
                if len > 0 {
                    ctx.checkpoint(true)?;
                    buffer
                        .as_mut_vec()
                        .extend_from_slice(&scalar_bufs[usize::from(slot_idx)][..len]);
                }
            }
        }
    }
    ctx.commit_string(buffer, total_chars)
}

#[cfg(test)]
mod float_format_tests {
    use super::format_f64;

    fn render(value: f64) -> String {
        let mut buf = [0u8; 40];
        String::from_utf8(format_f64(value, &mut buf).to_vec()).unwrap()
    }

    #[test]
    fn finite_floats_render_fixed_point_with_integral_suffix() {
        assert_eq!(render(0.0), "0.0");
        assert_eq!(render(-0.0), "-0.0");
        assert_eq!(render(1.5), "1.5");
        assert_eq!(render(4.0), "4.0");
        assert_eq!(render(-250.0), "-250.0");
        assert_eq!(render(0.25), "0.25");
        assert_eq!(render(3.0 + 0.5), "3.5");
    }

    #[test]
    fn integral_values_never_look_like_integers() {
        assert!(render(1e15).ends_with(".0"), "{}", render(1e15));
    }

    #[test]
    fn extreme_exponents_render_in_scientific_form() {
        assert_eq!(render(1e20), "1e20");
        assert_eq!(render(1e-5), "1e-5");
        assert_eq!(render(-2.5e300), "-2.5e300");
    }

    #[test]
    fn specials_render_lowercase() {
        assert_eq!(render(f64::NAN), "nan");
        assert_eq!(render(f64::INFINITY), "inf");
        assert_eq!(render(f64::NEG_INFINITY), "-inf");
    }

    #[test]
    fn rendering_round_trips() {
        for value in [0.1, 0.30000000000000004, 1.5e-10, -7.25e8, 1e15, 2.0] {
            let text = render(value);
            let parsed: f64 = text.parse().unwrap();
            assert_eq!(parsed.to_bits(), value.to_bits(), "{text}");
        }
    }
}
