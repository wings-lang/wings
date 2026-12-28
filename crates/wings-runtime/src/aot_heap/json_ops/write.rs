use super::super::context::HeapContext;
use super::super::json_codec::{MAX_JSON_BYTES, escape_into, escaped_len};
use super::super::json_query::{
    ObjectSetPlan, plan_array_push, plan_object_set, write_array_push_into, write_object_set_into,
};
use super::super::strings::format_i64_decimal;
use super::super::*;
use super::write_json;
use wings_stdlib::number::format_f64;

/// Bounded stack-inline byte snapshot matching `SHARED_BYTES_THRESHOLD`:
/// strings/keys/documents shorter than 256 B stay on the stack (zero Rust heap
/// allocation), while longer values promote to shared `Arc<[u8]>` in O(1).
const INLINE_SNAPSHOT_BYTES: usize = crate::heap::SHARED_BYTES_THRESHOLD;

#[allow(clippy::large_enum_variant)]
pub(super) enum JsonBytes {
    Inline {
        buf: [u8; INLINE_SNAPSHOT_BYTES],
        len: u16,
    },
    Shared(Arc<[u8]>),
}

impl std::ops::Deref for JsonBytes {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            Self::Inline { buf, len } => &buf[..usize::from(*len)],
            Self::Shared(arc) => arc,
        }
    }
}

/// Retain immutable bytes across checkpoints, including collection on resume,
/// without allocating a temporary `Arc<[u8]>` for strings under 256 bytes.
pub(super) fn snapshot(ctx: &mut HeapContext<'_>, encoded: i64) -> Result<JsonBytes, u32> {
    snapshot_with_chars(ctx, encoded).map(|(bytes, _)| bytes)
}

pub(super) fn snapshot_with_chars(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
) -> Result<(JsonBytes, usize), u32> {
    let heap = ctx.heap_mut();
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
        return Ok((
            JsonBytes::Inline {
                buf,
                len: len as u16,
            },
            char_len,
        ));
    }
    if let Some(shared) = heap
        .heap
        .share_bytes(reference, true)
        .map_err(|_| STATUS_INVALID_ROOT)?
    {
        return Ok((JsonBytes::Shared(shared), char_len));
    }
    let bytes = heap
        .heap
        .string_bytes(reference)
        .map(Arc::from)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    Ok((JsonBytes::Shared(bytes), char_len))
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
