//! Managed heap operations for canonical `json` values.
//!
//! A `json` value is immutable canonical JSON text stored in a string-layout
//! heap allocation, so most operations are byte-level scans or rebuilds over
//! that document. Nullable accessors materialize the `$Opt$` record schema the
//! compiler packs ahead of the operation arguments.

use super::collect::GcEscalation;
use super::context::HeapContext;
use super::json_codec::{JsonKind, canonicalize_accounted, escaped_len};
use super::json_index::AccountedVec;
use super::json_query::{
    array_from, array_item, as_bool, as_float, as_int, decode_string_accounted, entry_count,
    key_spans, object_get,
};
use super::*;

mod scalar;
mod write;
use write::{
    commit_accounted_string, snapshot, write_json_array, write_json_float, write_json_int,
    write_json_push, write_json_set, write_json_str,
};

pub(super) const MAX_WALK_ITEMS: usize = 4096;

fn json_document<'a>(ctx: &'a HeapContext<'_>, encoded: i64) -> Result<(HeapRef, &'a [u8]), u32> {
    let heap = ctx.heap();
    let reference = heap
        .heap
        .import_reference(encoded as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let (bytes, _) = heap
        .heap
        .string_view(reference)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    Ok((reference, bytes))
}

fn write_json(ctx: &mut HeapContext<'_>, bytes: &[u8]) -> Result<u64, u32> {
    ctx.allocate_string_slice(bytes)
}

/// Allocates the `$Opt$T` result record for a nullable accessor. `payload` is
/// the decoded payload when present; absent results write the type's default.
pub(super) fn write_opt(
    ctx: &mut HeapContext<'_>,
    schema: i64,
    payload: Option<OptPayload<'_>>,
) -> Result<u64, u32> {
    let index = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    let Some(named) = ctx.heap().named_layouts().get(index).copied() else {
        return Err(STATUS_INVALID_ROOT);
    };
    if named.count != 2 || named.types[0] != wings_abi::ValueType::Bool {
        return Err(STATUS_INVALID_ROOT);
    }
    let payload_ty = named.types[1];
    enum Value {
        Scalar(i64),
        Reference(HeapRef),
    }
    let present = payload.is_some();
    let encoded: Option<Value> = match (payload, payload_ty.is_reference()) {
        (Some(OptPayload::Scalar(value)), false) => Some(Value::Scalar(value)),
        (Some(OptPayload::Bytes(reference)), true)
            if payload_ty == wings_abi::ValueType::BytesRef =>
        {
            Some(Value::Reference(reference))
        }
        (Some(OptPayload::String(reference)), true)
            if matches!(
                payload_ty,
                wings_abi::ValueType::StringRef | wings_abi::ValueType::JsonRef
            ) =>
        {
            Some(Value::Reference(reference))
        }
        (Some(OptPayload::Text(bytes)), true) => {
            let allocated = ctx.allocate_string_slice(bytes)?;
            let reference = ctx
                .heap()
                .heap
                .import_reference(allocated)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            Some(Value::Reference(reference))
        }
        (None, _) => None,
        _ => return Err(STATUS_INVALID_ROOT),
    };
    let value_slot = match (encoded, payload_ty) {
        (Some(Value::Scalar(bits)), _) => scalar_record_value(payload_ty, bits)?,
        (Some(Value::Reference(reference)), _) => RecordValue::Ref(reference),
        (None, wings_abi::ValueType::Int)
        | (None, wings_abi::ValueType::Float)
        | (None, wings_abi::ValueType::Pid)
        | (None, wings_abi::ValueType::RequestId) => RecordValue::Int(0),
        (None, wings_abi::ValueType::Bool) => RecordValue::Bool(false),
        (None, wings_abi::ValueType::Unit) => RecordValue::Unit,
        (None, wings_abi::ValueType::BytesRef) => {
            let buffer = ctx.acquire_buffer(0)?;
            let allocated = ctx.commit_buffer(buffer)?;
            RecordValue::Ref(
                ctx.heap()
                    .heap
                    .import_reference(allocated)
                    .map_err(|_| STATUS_INVALID_ROOT)?,
            )
        }
        (None, ty) if ty.is_reference() => {
            // Reference slots must always hold valid heap references for GC
            // tracing; absent json/text payloads default to the canonical
            // `null` document (an empty string for plain str payloads).
            let default: &[u8] = if ty == wings_abi::ValueType::JsonRef {
                b"null"
            } else {
                b""
            };
            let allocated = ctx.allocate_string_slice(default)?;
            let reference = ctx
                .heap()
                .heap
                .import_reference(allocated)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            RecordValue::Ref(reference)
        }
        (None, _) => RecordValue::Unit,
    };
    let values = [RecordValue::Bool(present), value_slot];
    let layout = ctx.heap().heap.layout_for_index(named.layout_index);
    let RecordValue::Ref(payload) = value_slot else {
        return ctx.allocate_managed(layout, &values);
    };
    ctx.with_root(payload.encoded(), |ctx| {
        ctx.allocate_managed(layout, &values)
    })
}

pub(super) enum OptPayload<'a> {
    Bytes(HeapRef),
    String(HeapRef),
    Scalar(i64),
    Text(&'a [u8]),
}

fn scalar_record_value(ty: wings_abi::ValueType, bits: i64) -> Result<RecordValue, u32> {
    match ty {
        wings_abi::ValueType::Int | wings_abi::ValueType::Float => Ok(RecordValue::Int(bits)),
        wings_abi::ValueType::Bool => Ok(RecordValue::Bool(bits != 0)),
        wings_abi::ValueType::Unit => Ok(RecordValue::Unit),
        _ => Err(STATUS_INVALID_ROOT),
    }
}

pub(super) fn extend_array(ctx: &mut HeapContext<'_>, values: &[u64]) -> Result<u64, u32> {
    use super::json_query::{append, check_child};
    let (&base, items) = values.split_first().ok_or(STATUS_INVALID_CONTROL)?;
    let original = snapshot(ctx, base as i64)?;
    if original.len() < 2 || super::json_codec::kind(&original) != JsonKind::Arr {
        return Err(STATUS_INVALID_ROOT);
    }
    let separators = items.len().saturating_sub(usize::from(original.len() == 2));
    let mut length = separators;
    let mut chars = separators;
    {
        let heap = ctx.heap();
        for &encoded in values {
            let reference = heap
                .heap
                .import_reference(encoded)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let (bytes, count) = heap
                .heap
                .string_view(reference)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            length += bytes.len();
            chars += count;
        }
    }
    if length > super::json_codec::MAX_JSON_BYTES {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut buffer = ctx.acquire_buffer(length)?;
    let document = buffer.as_mut_vec();
    ctx.with_json_work(|work| append(document, &original[..original.len() - 1], work))?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    for &item in items {
        let bytes = snapshot(ctx, item as i64)?;
        ctx.with_json_work(|work| {
            check_child(&bytes, work)?;
            if document.len() > 1 {
                document.push(b',');
            }
            append(document, &bytes, work)
        })?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    }
    document.push(b']');
    ctx.commit_string(buffer, chars)
}

pub(super) fn pack_object(ctx: &mut HeapContext<'_>, parts: &[[u64; 2]]) -> Result<u64, u32> {
    let mut length = 2 + parts.len().saturating_sub(1);
    let mut chars = length;
    {
        let heap = ctx.heap();
        for &[key, value] in parts {
            let key_ref = heap
                .heap
                .import_reference(key)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let (key_bytes, key_chars) = heap
                .heap
                .string_view(key_ref)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let val_ref = heap
                .heap
                .import_reference(value)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let (val_bytes, val_chars) = heap
                .heap
                .string_view(val_ref)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let escaped_key_len = escaped_len(key_bytes);
            let escaped_key_chars = key_chars + (escaped_key_len - key_bytes.len());
            length = length
                .checked_add(escaped_key_len)
                .and_then(|n| n.checked_add(1))
                .and_then(|n| n.checked_add(val_bytes.len()))
                .filter(|&n| n <= super::json_codec::MAX_JSON_BYTES)
                .ok_or(wings_abi::STATUS_INVALID_STRING)?;
            chars += escaped_key_chars + 1 + val_chars;
        }
    }
    let mut buffer = ctx.acquire_buffer(length)?;
    let document = buffer.as_mut_vec();
    document.push(b'{');
    for &[key, value] in parts {
        let raw = snapshot(ctx, key as i64)?;
        let item = snapshot(ctx, value as i64)?;
        ctx.with_json_work(|work| {
            if document.len() > 1 {
                document.push(b',');
            }
            super::json_codec::escape_into(document, &raw, work)?;
            document.push(b':');
            super::json_query::check_child(&item, work)?;
            super::json_query::append(document, &item, work)
        })?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    }
    document.push(b'}');
    ctx.commit_string(buffer, chars)
}

fn lookup<'a>(
    ctx: &mut HeapContext<'_>,
    id: u64,
    document: &'a [u8],
    key: &[u8],
) -> Result<Option<&'a [u8]>, u32> {
    if document.first() != Some(&b'{') || document.len() <= 32 {
        return ctx.with_json_work(|work| object_get(document, key, work));
    }
    let (account, mut cache) = {
        let heap = ctx.heap_mut();
        let account = heap.account().clone();
        let cache = heap
            .cold
            .as_deref_mut()
            .and_then(|c| c.query.take())
            .unwrap_or_default();
        (account, cache)
    };
    let result = ctx.with_json_work(|work| cache.lookup(id, document, key, &account, work))?;
    if let Ok(cold) = ctx.heap_mut().try_ensure_cold() {
        cold.query = Some(cache);
    }
    Ok(result)
}

/// Fused scalar JSON accessor (`HEAP_JSON_SCALAR`).
///
/// # Safety
/// `output` must point to a 3-`i64` scratch buffer containing
/// `[conversion, value, key]` and valid for writing two `u64` result words.
pub(super) unsafe fn scalar_call(
    ctx: &mut HeapContext<'_>,
    argument: u64,
    output: *mut u64,
) -> u32 {
    if argument == 0 || argument != output as usize as u64 {
        return STATUS_INVALID_ROOT;
    }
    // SAFETY: Caller passes the stack scratch pointer as both `argument` and `output`.
    let args = unsafe { *output.cast::<[i64; 3]>() };
    match scalar::convert(ctx, args) {
        Ok((flags, value)) => {
            // SAFETY: Scratch buffer holds at least 24 bytes (two `u64` output words).
            unsafe {
                *output.add(1) = value;
                *output = flags;
            }
            wings_abi::STATUS_OK
        }
        Err(status) => status,
    }
}

pub(super) fn json_call(
    ctx: &mut HeapContext<'_>,
    operation: wings_abi::HeapOp,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_abi::HeapOp;
    match operation {
        HeapOp::JsonNull => write_json(ctx, b"null"),
        HeapOp::JsonBool => {
            let text: &[u8] = if arguments[0] != 0 { b"true" } else { b"false" };
            write_json(ctx, text)
        }
        HeapOp::JsonInt => write_json_int(ctx, arguments[0]),
        HeapOp::JsonFloat => write_json_float(ctx, arguments[0] as u64),
        HeapOp::JsonStr => write_json_str(ctx, arguments[0]),
        HeapOp::JsonObject => write_json(ctx, b"{}"),
        HeapOp::JsonArray => write_json_array(ctx, arguments[0]),
        HeapOp::JsonRender => {
            // Identity conversion: the canonical document already is a
            // string-layout allocation.
            let (reference, _) = json_document(ctx, arguments[0])?;
            Ok(reference.encoded())
        }
        HeapOp::JsonLen => {
            let bytes = snapshot(ctx, arguments[0])?;
            ctx.with_json_work(|work| entry_count(&bytes, work) as u64)
        }
        HeapOp::JsonKind => {
            let (_, bytes) = json_document(ctx, arguments[0])?;
            let tag = match super::json_codec::kind(bytes) {
                JsonKind::Null => 0,
                JsonKind::Bool => 1,
                JsonKind::Int => 2,
                JsonKind::Float => 3,
                JsonKind::Str => 4,
                JsonKind::Arr => 5,
                JsonKind::Obj => 6,
            };
            Ok(tag)
        }
        HeapOp::JsonParse => {
            let text = snapshot(ctx, arguments[1])?;
            let parsed = run_accounted_json(ctx, |work| canonicalize_accounted(&text, work).ok())?;
            if let Some(accounted) = parsed {
                let encoded = commit_accounted_string(ctx, accounted)?;
                let reference = ctx
                    .heap()
                    .heap
                    .import_reference(encoded)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                ctx.with_root(encoded, |ctx| {
                    write_opt(ctx, arguments[0], Some(OptPayload::String(reference)))
                })
            } else {
                write_opt(ctx, arguments[0], None)
            }
        }
        HeapOp::JsonGet => {
            let key = snapshot(ctx, arguments[2])?;
            let document = snapshot(ctx, arguments[1])?;
            let found = lookup(ctx, arguments[1] as u64, &document, &key)?;
            let payload = found.map(OptPayload::Text);
            write_opt(ctx, arguments[0], payload)
        }
        HeapOp::JsonAt | HeapOp::JsonItem => {
            let index = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_ROOT)?;
            let document = snapshot(ctx, arguments[1])?;
            let found = if document.first() == Some(&b'[') && document.len() > 16 {
                let id = arguments[1] as u64;
                let mut cursor = ctx
                    .heap()
                    .cold
                    .as_ref()
                    .and_then(|cold| cold.query.as_ref())
                    .filter(|cache| cache.array == id)
                    .map_or((0, 1), |cache| cache.cursor);
                let result =
                    ctx.with_json_work(|work| array_from(&document, index, &mut cursor, work))?;
                if let Ok(cold) = ctx.heap_mut().try_ensure_cold() {
                    let cache = cold.query.get_or_insert_default();
                    cache.array = id;
                    cache.cursor = cursor;
                }
                result
            } else {
                ctx.with_json_work(|work| array_item(&document, index, work))?
            };
            if operation == HeapOp::JsonItem {
                return write_json(ctx, found.ok_or(STATUS_INVALID_ROOT)?);
            }
            let payload = found.map(OptPayload::Text);
            write_opt(ctx, arguments[0], payload)
        }
        HeapOp::JsonAsStr => {
            let document = snapshot(ctx, arguments[1])?;
            let raw = run_accounted_json(ctx, |work| decode_string_accounted(&document, work))?;
            if let Some(accounted) = raw {
                let encoded = commit_accounted_string(ctx, accounted)?;
                let reference = ctx
                    .heap()
                    .heap
                    .import_reference(encoded)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                ctx.with_root(encoded, |ctx| {
                    write_opt(ctx, arguments[0], Some(OptPayload::String(reference)))
                })
            } else {
                write_opt(ctx, arguments[0], None)
            }
        }
        HeapOp::JsonAsInt => {
            let (_, document) = json_document(ctx, arguments[1])?;
            let found = as_int(document).map(OptPayload::Scalar);
            write_opt(ctx, arguments[0], found)
        }
        HeapOp::JsonAsFloat => {
            let (_, document) = json_document(ctx, arguments[1])?;
            let found = as_float(document).map(|value| OptPayload::Scalar(value.to_bits() as i64));
            write_opt(ctx, arguments[0], found)
        }
        HeapOp::JsonAsBool => {
            let (_, document) = json_document(ctx, arguments[1])?;
            let found = as_bool(document).map(|value| OptPayload::Scalar(i64::from(value)));
            write_opt(ctx, arguments[0], found)
        }
        HeapOp::JsonSet => write_json_set(ctx, arguments[0], arguments[1], arguments[2]),
        HeapOp::JsonPush => write_json_push(ctx, arguments[0], arguments[1]),
        HeapOp::JsonKeys => {
            let document = snapshot(ctx, arguments[0])?;
            let spans = run_accounted_json(ctx, |work| key_spans(&document, work).ok())?
                .unwrap_or_else(AccountedVec::new);
            let mut rev = spans.as_slice().iter().rev();
            build_string_list(ctx, spans.len(), |ctx| {
                let &(start, end) = rev.next().ok_or(STATUS_INVALID_ROOT)?;
                let literal = &document[start as usize..end as usize];
                let inner = &literal[1..literal.len() - 1];
                if !inner.contains(&b'\\') {
                    return ctx.allocate_string_slice(inner);
                }
                let decoded =
                    run_accounted_json(ctx, |work| decode_string_accounted(literal, work))?
                        .ok_or(STATUS_INVALID_ROOT)?;
                commit_accounted_string(ctx, decoded)
            })
        }
        _ => Err(STATUS_INVALID_CONTROL),
    }
}

fn run_accounted_json<T>(
    ctx: &mut HeapContext<'_>,
    mut execute: impl FnMut(&mut super::json_index::JsonWork<'_>) -> T,
) -> Result<T, u32> {
    let mut gc = GcEscalation::None;
    loop {
        match ctx.with_json_work(&mut execute) {
            Ok(value) => return Ok(value),
            Err(STATUS_HEAP_EXHAUSTED) => {
                if gc == GcEscalation::None && ctx.heap().heap.has_spare_buffers() {
                    ctx.heap_mut().heap.drop_spare_buffer();
                    if let Ok(value) = ctx.with_json_work(&mut execute) {
                        return Ok(value);
                    }
                }
                if !ctx.collect_for_retry(&mut gc)? {
                    return Err(STATUS_HEAP_EXHAUSTED);
                }
            }
            Err(status) => return Err(status),
        }
    }
}

pub(super) fn build_string_list(
    ctx: &mut HeapContext<'_>,
    count: usize,
    mut next_back: impl FnMut(&mut HeapContext<'_>) -> Result<u64, u32>,
) -> Result<u64, u32> {
    let empty_layout = ctx.heap().heap.layout_for_index(0);
    let cons_layout = ctx.heap().heap.layout_for_index(2);
    let mut encoded = ctx.allocate_managed(empty_layout, &[RecordValue::Unit])?;
    for _ in 0..count {
        encoded = ctx.with_root_pair([encoded, encoded], |ctx, head_slot| {
            let head_encoded = next_back(ctx)?;
            head_slot.set(head_encoded);
            let (head, tail) = {
                let heap = ctx.heap();
                let head = heap
                    .heap
                    .import_reference(head_encoded)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                let tail = heap
                    .heap
                    .import_reference(encoded)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                (head, tail)
            };
            ctx.allocate_managed(
                cons_layout,
                &[RecordValue::Ref(head), RecordValue::Ref(tail)],
            )
        })?;
    }
    Ok(encoded)
}
