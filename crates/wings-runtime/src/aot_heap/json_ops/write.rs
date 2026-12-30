use super::super::context::HeapContext;
use super::super::json_codec::{MAX_JSON_BYTES, escape_into, escaped_len};
use super::super::json_index::AccountedVec;
use super::super::json_query::{
    ObjectSetPlan, plan_array_push, plan_object_set, write_array_push_into, write_object_set_into,
};
use super::super::strings::format_i64_decimal;
use super::super::*;
use super::write_json;
use wings_stdlib::number::format_f64;

/// Bounded stack-inline byte snapshot matching `SHARED_BYTES_THRESHOLD`:
/// strings/keys/documents shorter than 256 B stay on the stack (zero Rust heap
/// allocation), while longer values promote to immutable `SharedBytes` (reusing
/// exact-capacity storage or copying in bounded accounted chunks).
const INLINE_SNAPSHOT_BYTES: usize = crate::heap::SHARED_BYTES_THRESHOLD;

#[allow(clippy::large_enum_variant)]
pub(super) enum JsonBytes {
    Inline {
        buf: [u8; INLINE_SNAPSHOT_BYTES],
        len: u16,
    },
    Shared {
        data: crate::heap::SharedBytes,
        _charge: Option<crate::Reservation>,
    },
}

impl std::ops::Deref for JsonBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Shared { data, .. } => data,
        }
    }
}

/// Retain immutable bytes across checkpoints, including collection on resume,
/// without allocating temporary heap storage for strings under 256 bytes.
pub(super) fn snapshot(ctx: &mut HeapContext<'_>, encoded: i64) -> Result<JsonBytes, u32> {
    snapshot_with_chars(ctx, encoded).map(|(bytes, _)| bytes)
}

pub(super) fn snapshot_with_chars(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
) -> Result<(JsonBytes, usize), u32> {
    let (reference, len, char_len, inline) = {
        let heap = ctx.heap();
        let reference = heap
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let (bytes, char_len) = heap
            .heap
            .string_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if bytes.len() <= INLINE_SNAPSHOT_BYTES {
            let mut buf = [0u8; INLINE_SNAPSHOT_BYTES];
            let len = bytes.len();
            buf[..len].copy_from_slice(bytes);
            (
                reference,
                len,
                char_len,
                Some(JsonBytes::Inline {
                    buf,
                    len: len as u16,
                }),
            )
        } else {
            (reference, bytes.len(), char_len, None)
        }
    };
    if let Some(inline) = inline {
        return Ok((inline, char_len));
    }
    if let Some(shared) =
        super::super::shared_transfer::share_bytes_for_transfer_ctx(ctx, reference, true, false)?
    {
        return Ok((
            JsonBytes::Shared {
                data: shared,
                _charge: None,
            },
            char_len,
        ));
    }
    let account = ctx.heap().account().clone();
    let charge = match account.reserve_bytes(len as u64) {
        Ok(charge) => charge,
        Err(_) => {
            ctx.drain_deferred_maps()?;
            ctx.heap_mut().heap.drop_spare_buffer();
            account
                .reserve_bytes(len as u64)
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
        }
    };
    let mut copy_buf = Vec::new();
    copy_buf
        .try_reserve_exact(len)
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
    let mut offset = 0usize;
    while offset < len {
        let granted = ctx.checkpoint_byte_batch(len - offset)?;
        let end = offset.saturating_add(granted.saturating_mul(256)).min(len);
        let bytes = ctx
            .heap()
            .heap
            .string_bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if bytes.len() != len {
            return Err(STATUS_INVALID_ROOT);
        }
        copy_buf.extend_from_slice(&bytes[offset..end]);
        offset = end;
    }
    let shared = crate::heap::SharedBytes::from_exact_vec(copy_buf);
    Ok((
        JsonBytes::Shared {
            data: shared,
            _charge: Some(charge),
        },
        char_len,
    ))
}

#[inline]
fn utf8_char_count(bytes: &[u8]) -> usize {
    if bytes.is_ascii() {
        bytes.len()
    } else {
        debug_assert!(std::str::from_utf8(bytes).is_ok());
        // SAFETY: inputs are slices of already-validated UTF-8 managed strings.
        unsafe { std::str::from_utf8_unchecked(bytes) }
            .chars()
            .count()
    }
}

pub(super) fn commit_accounted_string(
    ctx: &mut HeapContext<'_>,
    accounted: AccountedVec<u8>,
) -> Result<u64, u32> {
    let (data, charge) = accounted.into_parts();
    if let Some(charge) = charge
        && data.len() == data.capacity()
        && charge.amount().bytes == data.len() as u64
    {
        let mut char_len = 0usize;
        let mut offset = 0usize;
        while offset < data.len() {
            let batch_chunks = ctx.checkpoint_byte_batch(data.len() - offset)?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(data.len());
            let (valid, chars) =
                super::super::strings::utf8_chunk_chars(&data[offset..end], end < data.len())?;
            char_len += chars;
            offset += valid.len();
        }
        let heap_id = ctx.heap().heap.identity();
        let buffer = crate::heap::ByteBuffer::from_exact_owned(heap_id, data, charge);
        return ctx.commit_string(buffer, char_len);
    }
    ctx.allocate_string_slice(&data)
}

pub(super) fn write_json_int(ctx: &mut HeapContext<'_>, value: i64) -> Result<u64, u32> {
    let mut buf = [0u8; 24];
    let text = format_i64_decimal(value, &mut buf);
    write_json(ctx, text)
}

pub(super) fn write_json_float(ctx: &mut HeapContext<'_>, bits: u64) -> Result<u64, u32> {
    let value = f64::from_bits(bits);
    if !value.is_finite() {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut buf = [0u8; 40];
    let text = format_f64(value, &mut buf);
    write_json(ctx, text)
}

pub(super) fn write_json_str(ctx: &mut HeapContext<'_>, encoded: i64) -> Result<u64, u32> {
    let (raw, raw_chars) = snapshot_with_chars(ctx, encoded)?;
    let total_len = escaped_len(&raw);
    if total_len > MAX_JSON_BYTES {
        ctx.record_limit(
            "json_str",
            crate::LimitKind::JsonBytes,
            total_len as u64,
            MAX_JSON_BYTES as u64,
            None,
        );
        return Err(wings_abi::STATUS_INVALID_STRING);
    }
    let mut buffer = ctx.acquire_buffer(total_len)?;
    ctx.with_json_work(|work| escape_into(buffer.as_mut_vec(), &raw, work))?
        .map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
    let total_chars = raw_chars + (total_len - raw.len());
    debug_assert_eq!(buffer.as_slice().len(), total_len);
    debug_assert_eq!(utf8_char_count(buffer.as_slice()), total_chars);
    ctx.commit_string(buffer, total_chars)
}

pub(super) fn write_json_set(
    ctx: &mut HeapContext<'_>,
    doc_encoded: i64,
    key_encoded: i64,
    val_encoded: i64,
) -> Result<u64, u32> {
    let (document, doc_chars) = snapshot_with_chars(ctx, doc_encoded)?;
    let (key, key_chars) = snapshot_with_chars(ctx, key_encoded)?;
    let (value, val_chars) = snapshot_with_chars(ctx, val_encoded)?;
    let plan = ctx
        .with_json_work(|work| plan_object_set(&document, &key, &value, work))?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let total_len = plan.total_len();
    let total_chars = match plan {
        ObjectSetPlan::Replace { start, end, .. } => {
            let removed_chars = utf8_char_count(&document[start..end]);
            doc_chars - removed_chars + val_chars
        }
        ObjectSetPlan::Append {
            escaped_key_len, ..
        } => {
            let sep = usize::from(document.len() > 2);
            let escaped_key_chars = key_chars + (escaped_key_len - key.len());
            doc_chars + sep + escaped_key_chars + 1 + val_chars
        }
    };
    let mut buffer = ctx.acquire_buffer(total_len)?;
    ctx.with_json_work(|work| {
        write_object_set_into(buffer.as_mut_vec(), &document, &key, &value, &plan, work)
    })?
    .map_err(|_| STATUS_INVALID_ROOT)?;
    debug_assert_eq!(buffer.as_slice().len(), total_len);
    debug_assert_eq!(utf8_char_count(buffer.as_slice()), total_chars);
    ctx.commit_string(buffer, total_chars)
}

pub(super) fn write_json_push(
    ctx: &mut HeapContext<'_>,
    doc_encoded: i64,
    val_encoded: i64,
) -> Result<u64, u32> {
    let (document, doc_chars) = snapshot_with_chars(ctx, doc_encoded)?;
    let (value, val_chars) = snapshot_with_chars(ctx, val_encoded)?;
    let total_len = ctx
        .with_json_work(|work| plan_array_push(&document, &value, work))?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let sep = usize::from(document.len() > 2);
    let total_chars = doc_chars + sep + val_chars;
    let mut buffer = ctx.acquire_buffer(total_len)?;
    ctx.with_json_work(|work| write_array_push_into(buffer.as_mut_vec(), &document, &value, work))?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    debug_assert_eq!(buffer.as_slice().len(), total_len);
    debug_assert_eq!(utf8_char_count(buffer.as_slice()), total_chars);
    ctx.commit_string(buffer, total_chars)
}

/// Copies canonical element documents out of a `[json]` typed list directly into an
/// exact accounted string buffer.
pub(super) fn write_json_array(ctx: &mut HeapContext<'_>, encoded_list: i64) -> Result<u64, u32> {
    let head_list = ctx
        .heap()
        .list_reference(encoded_list as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let mut current = head_list;
    let mut total_len = 2usize;
    let mut total_chars = 2usize;
    let mut count = 0usize;
    loop {
        ctx.checkpoint(true)?;
        let (done, item_len, item_chars, next_node) = {
            let heap = ctx.heap();
            if heap
                .heap
                .has_layout(current, heap.heap.layout_for_index(0))
                .unwrap_or(false)
            {
                (true, 0, 0, current)
            } else {
                if count >= super::MAX_WALK_ITEMS {
                    return Err(STATUS_INVALID_ROOT);
                }
                if !heap
                    .heap
                    .has_layout(current, heap.heap.layout_for_index(2))
                    .unwrap_or(false)
                {
                    return Err(STATUS_INVALID_ROOT);
                }
                let head = match heap.heap.get(current, 0) {
                    Ok(RecordValue::Ref(reference)) => reference,
                    _ => return Err(STATUS_INVALID_ROOT),
                };
                let (bytes, chars) = heap
                    .heap
                    .string_view(head)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                let next_node = match heap.heap.get(current, 1) {
                    Ok(RecordValue::Ref(tail)) => tail,
                    _ => return Err(STATUS_INVALID_ROOT),
                };
                (false, bytes.len(), chars, next_node)
            }
        };
        if done {
            break;
        }
        let sep = usize::from(count != 0);
        let next_len = total_len.saturating_add(sep).saturating_add(item_len);
        if next_len > MAX_JSON_BYTES {
            ctx.record_limit(
                "json_array",
                crate::LimitKind::JsonBytes,
                next_len as u64,
                MAX_JSON_BYTES as u64,
                None,
            );
            return Err(wings_abi::STATUS_INVALID_STRING);
        }
        total_len = next_len;
        total_chars += sep + item_chars;
        count += 1;
        current = next_node;
    }
    let mut buffer = ctx.acquire_buffer(total_len)?;
    let document = buffer.as_mut_vec();
    document.push(b'[');
    current = head_list;
    for index in 0..count {
        ctx.checkpoint(true)?;
        let (head, next_node) = {
            let heap = ctx.heap();
            let head = match heap.heap.get(current, 0) {
                Ok(RecordValue::Ref(reference)) => reference,
                _ => return Err(STATUS_INVALID_ROOT),
            };
            let next_node = match heap.heap.get(current, 1) {
                Ok(RecordValue::Ref(tail)) => tail,
                _ => return Err(STATUS_INVALID_ROOT),
            };
            (head, next_node)
        };
        if index != 0 {
            document.push(b',');
        }
        let item = snapshot(ctx, head.encoded() as i64)?;
        ctx.with_json_work(|work| {
            super::super::json_query::check_child(&item, work)?;
            super::super::json_query::append(document, &item, work)
        })?
        .map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
        current = next_node;
    }
    document.push(b']');
    ctx.commit_string(buffer, total_chars)
}
