use super::super::json_codec::{MAX_JSON_BYTES, escape_into, escaped_len};
use super::super::json_query::{
    ObjectSetPlan, plan_array_push, plan_object_set, write_array_push_into, write_object_set_into,
};
use super::super::ops::{acquire_managed_buffer, heap_mut};
use super::super::strings::{commit_string, format_i64_decimal};
use super::super::*;
use super::{with_work, write_json};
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
pub(super) unsafe fn snapshot(context: &ScalarContext, encoded: i64) -> Result<JsonBytes, u32> {
    unsafe { snapshot_with_chars(context, encoded) }.map(|(bytes, _)| bytes)
}

pub(super) unsafe fn snapshot_with_chars(
    context: &ScalarContext,
    encoded: i64,
) -> Result<(JsonBytes, usize), u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_mut(pointer) };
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
        // SAFETY: inputs are slices of already-validated UTF-8 managed strings.
        debug_assert!(std::str::from_utf8(bytes).is_ok());
        unsafe { std::str::from_utf8_unchecked(bytes) }
            .chars()
            .count()
    }
}

pub(super) unsafe fn write_json_int(context: &mut ScalarContext, value: i64) -> Result<u64, u32> {
    let mut buf = [0u8; 24];
    let text = format_i64_decimal(value, &mut buf);
    unsafe { write_json(context, text) }
}

pub(super) unsafe fn write_json_float(context: &mut ScalarContext, bits: u64) -> Result<u64, u32> {
    let value = f64::from_bits(bits);
    if !value.is_finite() {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut buf = [0u8; 40];
    let text = format_f64(value, &mut buf);
    unsafe { write_json(context, text) }
}

pub(super) unsafe fn write_json_str(context: &mut ScalarContext, encoded: i64) -> Result<u64, u32> {
    let (raw, raw_chars) = unsafe { snapshot_with_chars(context, encoded) }?;
    let total_len = escaped_len(&raw);
    if total_len > MAX_JSON_BYTES {
        return Err(wings_abi::STATUS_INVALID_STRING);
    }
    let mut buffer = unsafe { acquire_managed_buffer(context, total_len) }?;
    unsafe { with_work(context, |work| escape_into(buffer.as_mut_vec(), &raw, work)) }?
        .map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
    let total_chars = raw_chars + (total_len - raw.len());
    debug_assert_eq!(buffer.as_slice().len(), total_len);
    debug_assert_eq!(utf8_char_count(buffer.as_slice()), total_chars);
    unsafe { commit_string(context, buffer, total_chars) }
}

pub(super) unsafe fn write_json_set(
    context: &mut ScalarContext,
    doc_encoded: i64,
    key_encoded: i64,
    val_encoded: i64,
) -> Result<u64, u32> {
    let (document, doc_chars) = unsafe { snapshot_with_chars(context, doc_encoded) }?;
    let (key, key_chars) = unsafe { snapshot_with_chars(context, key_encoded) }?;
    let (value, val_chars) = unsafe { snapshot_with_chars(context, val_encoded) }?;
    let plan = unsafe {
        with_work(context, |work| {
            plan_object_set(&document, &key, &value, work)
        })
    }?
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
    let mut buffer = unsafe { acquire_managed_buffer(context, total_len) }?;
    unsafe {
        with_work(context, |work| {
            write_object_set_into(buffer.as_mut_vec(), &document, &key, &value, &plan, work)
        })
    }?
    .map_err(|_| STATUS_INVALID_ROOT)?;
    debug_assert_eq!(buffer.as_slice().len(), total_len);
    debug_assert_eq!(utf8_char_count(buffer.as_slice()), total_chars);
    unsafe { commit_string(context, buffer, total_chars) }
}

pub(super) unsafe fn write_json_push(
    context: &mut ScalarContext,
    doc_encoded: i64,
    val_encoded: i64,
) -> Result<u64, u32> {
    let (document, doc_chars) = unsafe { snapshot_with_chars(context, doc_encoded) }?;
    let (value, val_chars) = unsafe { snapshot_with_chars(context, val_encoded) }?;
    let total_len = unsafe { with_work(context, |work| plan_array_push(&document, &value, work)) }?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let sep = usize::from(document.len() > 2);
    let total_chars = doc_chars + sep + val_chars;
    let mut buffer = unsafe { acquire_managed_buffer(context, total_len) }?;
    unsafe {
        with_work(context, |work| {
            write_array_push_into(buffer.as_mut_vec(), &document, &value, work)
        })
    }?
    .map_err(|_| STATUS_INVALID_ROOT)?;
    debug_assert_eq!(buffer.as_slice().len(), total_len);
    debug_assert_eq!(utf8_char_count(buffer.as_slice()), total_chars);
    unsafe { commit_string(context, buffer, total_chars) }
}
