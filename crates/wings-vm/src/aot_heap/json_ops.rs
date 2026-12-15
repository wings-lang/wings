//! Managed heap operations for canonical `json` values.
//!
//! A `json` value is immutable canonical JSON text stored in a string-layout
//! heap allocation, so most operations are byte-level scans or rebuilds over
//! that document. Nullable accessors materialize the `$Opt$` record schema the
//! compiler packs ahead of the operation arguments.

use super::json_codec::{JsonKind, canonicalize, escape_into};
use super::json_query::{
    array_item, array_push, as_bool, as_float, as_int, decode_string, entry_count, keys,
    object_get, object_set, render_float, render_int,
};
use super::ops::heap_ref;
use super::strings::allocate_short_string;
use super::*;

const MAX_WALK_ITEMS: usize = 4096;

unsafe fn json_document<'a>(
    context: &ScalarContext,
    encoded: i64,
) -> Result<(HeapRef, &'a [u8]), u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_ref(pointer) };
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

/// Reads the decoded raw bytes of a managed string argument.
unsafe fn string_bytes<'a>(context: &ScalarContext, encoded: i64) -> Result<&'a [u8], u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_ref(pointer) };
    let reference = heap
        .heap
        .import_reference(encoded as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    heap.heap
        .string_bytes(reference)
        .map_err(|_| STATUS_INVALID_ROOT)
}

unsafe fn write_json(context: &mut ScalarContext, bytes: &[u8]) -> Result<u64, u32> {
    unsafe { allocate_short_string(context, bytes) }
}

/// Allocates the `$Opt$T` result record for a nullable accessor. `payload` is
/// the decoded payload when present; absent results write the type's default.
unsafe fn write_opt(
    context: &mut ScalarContext,
    schema: i64,
    payload: Option<OptPayload>,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let index = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    let Some(named) = unsafe { heap_ref(pointer) }.named.get(index).copied() else {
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
        (Some(OptPayload::Text(bytes)), true) => {
            let allocated = unsafe { allocate_short_string(context, bytes) }?;
            let reference = unsafe { heap_ref(pointer) }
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
        (None, ty) if ty.is_reference() => {
            // Reference slots must always hold valid heap references for GC
            // tracing; absent json/text payloads default to the canonical
            // `null` document (an empty string for plain str payloads).
            let default: &[u8] = if ty == wings_abi::ValueType::JsonRef {
                b"null"
            } else {
                b""
            };
            let allocated = unsafe { allocate_short_string(context, default) }?;
            let reference = unsafe { heap_ref(pointer) }
                .heap
                .import_reference(allocated)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            RecordValue::Ref(reference)
        }
        (None, _) => RecordValue::Unit,
    };
    let values = [RecordValue::Bool(present), value_slot];
    let layout = unsafe { heap_ref(pointer) }
        .heap
        .layout_for_index(named.layout_index);
    let RecordValue::Ref(payload) = value_slot else {
        return unsafe { allocate_managed(context, layout, &values) };
    };
    let slot = payload.encoded();
    let frame = ShadowFrame {
        previous: context.roots,
        slots: &slot,
        count: 1,
    };
    context.roots = &frame;
    let result = unsafe { allocate_managed(context, layout, &values) };
    context.roots = frame.previous;
    result
}

enum OptPayload<'a> {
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

pub(super) unsafe fn json_call(
    context: &mut ScalarContext,
    operation: u32,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_abi::*;
    match operation {
        HEAP_JSON_NULL => unsafe { write_json(context, b"null") },
        HEAP_JSON_BOOL => {
            let text: &[u8] = if arguments[0] != 0 { b"true" } else { b"false" };
            unsafe { write_json(context, text) }
        }
        HEAP_JSON_INT => unsafe { write_json(context, &render_int(arguments[0])) },
        HEAP_JSON_FLOAT => {
            let bits = arguments[0] as u64;
            let rendered = render_float(f64::from_bits(bits)).map_err(|_| STATUS_INVALID_ROOT)?;
            unsafe { write_json(context, &rendered) }
        }
        HEAP_JSON_STR => {
            let raw = unsafe { string_bytes(context, arguments[0]) }?;
            let mut document = Vec::with_capacity(raw.len() + 2);
            escape_into(&mut document, raw);
            unsafe { write_json(context, &document) }
        }
        HEAP_JSON_OBJECT => unsafe { write_json(context, b"{}") },
        HEAP_JSON_ARRAY => {
            let elements = unsafe { collect_json_elements(context, arguments[0]) }?;
            let mut document = vec![b'['];
            for (index, (_, bytes)) in elements.iter().enumerate() {
                if index != 0 {
                    document.push(b',');
                }
                document.extend_from_slice(bytes);
            }
            document.push(b']');
            if document.len() > 65536 {
                return Err(STATUS_INVALID_STRING);
            }
            unsafe { write_json(context, &document) }
        }
        HEAP_JSON_RENDER => {
            // Identity conversion: the canonical document already is a
            // string-layout allocation.
            let (reference, _) = unsafe { json_document(context, arguments[0]) }?;
            Ok(reference.encoded())
        }
        HEAP_JSON_LEN => {
            let (_, bytes) = unsafe { json_document(context, arguments[0]) }?;
            crate::execution::runtime_checkpoint(context, true)?;
            Ok(entry_count(bytes) as u64)
        }
        HEAP_JSON_KIND => {
            let (_, bytes) = unsafe { json_document(context, arguments[0]) }?;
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
        HEAP_JSON_PARSE => {
            let text = unsafe { string_bytes(context, arguments[1]) }?.to_vec();
            crate::execution::runtime_checkpoint_batch(context, text.len().div_ceil(256) + 1)?;
            let parsed = canonicalize(&text).ok();
            let payload = parsed.as_deref().map(OptPayload::Text);
            unsafe { write_opt(context, arguments[0], payload) }
        }
        HEAP_JSON_GET => {
            let key = unsafe { string_bytes(context, arguments[2]) }?.to_vec();
            let found = {
                let (_, document) = unsafe { json_document(context, arguments[1]) }?;
                crate::execution::runtime_checkpoint_batch(
                    context,
                    document.len().div_ceil(256) + 1,
                )?;
                // Copy the matched subdocument out of the managed heap before
                // result allocation: collection during `write_opt` must never
                // observe a borrow into heap memory.
                object_get(document, &key).map(<[u8]>::to_vec)
            };
            let payload = found.as_deref().map(OptPayload::Text);
            unsafe { write_opt(context, arguments[0], payload) }
        }
        HEAP_JSON_AT => {
            let index = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_ROOT)?;
            let found = {
                let (_, document) = unsafe { json_document(context, arguments[1]) }?;
                crate::execution::runtime_checkpoint_batch(
                    context,
                    document.len().div_ceil(256) + 1,
                )?;
                array_item(document, index).map(<[u8]>::to_vec)
            };
            let payload = found.as_deref().map(OptPayload::Text);
            unsafe { write_opt(context, arguments[0], payload) }
        }
        HEAP_JSON_AS_STR => {
            let raw = {
                let (_, document) = unsafe { json_document(context, arguments[1]) }?;
                decode_string(document)
            };
            let payload = raw.as_deref().map(OptPayload::Text);
            unsafe { write_opt(context, arguments[0], payload) }
        }
        HEAP_JSON_AS_INT => {
            let (_, document) = unsafe { json_document(context, arguments[1]) }?;
            let found = as_int(document).map(OptPayload::Scalar);
            unsafe { write_opt(context, arguments[0], found) }
        }
        HEAP_JSON_AS_FLOAT => {
            let (_, document) = unsafe { json_document(context, arguments[1]) }?;
            let found = as_float(document).map(|value| OptPayload::Scalar(value.to_bits() as i64));
            unsafe { write_opt(context, arguments[0], found) }
        }
        HEAP_JSON_AS_BOOL => {
            let (_, document) = unsafe { json_document(context, arguments[1]) }?;
            let found = as_bool(document).map(|value| OptPayload::Scalar(i64::from(value)));
            unsafe { write_opt(context, arguments[0], found) }
        }
        HEAP_JSON_SET => {
            let document = unsafe { json_document(context, arguments[0]) }?.1.to_vec();
            let key = unsafe { string_bytes(context, arguments[1]) }?.to_vec();
            let value = unsafe { json_document(context, arguments[2]) }?.1.to_vec();
            crate::execution::runtime_checkpoint_batch(
                context,
                (document.len() + value.len()).div_ceil(256) + 1,
            )?;
            let rebuilt = object_set(&document, &key, &value).map_err(|_| STATUS_INVALID_ROOT)?;
            unsafe { write_json(context, &rebuilt) }
        }
        HEAP_JSON_PUSH => {
            let document = unsafe { json_document(context, arguments[0]) }?.1.to_vec();
            let value = unsafe { json_document(context, arguments[1]) }?.1.to_vec();
            crate::execution::runtime_checkpoint_batch(
                context,
                (document.len() + value.len()).div_ceil(256) + 1,
            )?;
            let rebuilt = array_push(&document, &value).map_err(|_| STATUS_INVALID_ROOT)?;
            unsafe { write_json(context, &rebuilt) }
        }
        HEAP_JSON_KEYS => {
            let (_, document) = unsafe { json_document(context, arguments[0]) }?;
            crate::execution::runtime_checkpoint_batch(context, document.len().div_ceil(256) + 1)?;
            let decoded = keys(document);
            unsafe { write_string_list(context, &decoded) }
        }
        _ => Err(STATUS_INVALID_CONTROL),
    }
}

/// Copies canonical element documents out of a `[json]` typed list.
unsafe fn collect_json_elements(
    context: &mut ScalarContext,
    encoded_list: i64,
) -> Result<Vec<(HeapRef, Vec<u8>)>, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_ref(pointer) };
    let mut current = heap
        .list_reference(encoded_list as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let mut elements = Vec::new();
    loop {
        if elements.len() >= MAX_WALK_ITEMS {
            return Err(STATUS_INVALID_ROOT);
        }
        crate::execution::runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
        if heap
            .heap
            .has_layout(current, heap.heap.layout_for_index(0))
            .unwrap_or(false)
        {
            return Ok(elements);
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
        let (bytes, _) = heap
            .heap
            .string_view(head)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        elements.push((head, bytes.to_vec()));
        current = match heap.heap.get(current, 1) {
            Ok(RecordValue::Ref(tail)) => tail,
            _ => return Err(STATUS_INVALID_ROOT),
        };
    }
}

/// Builds a `[str]` typed list (ref-cons chains) from decoded key bytes.
unsafe fn write_string_list(context: &mut ScalarContext, items: &[Vec<u8>]) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let empty_layout = unsafe { heap_ref(pointer) }.heap.layout_for_index(0);
    let cons_layout = unsafe { heap_ref(pointer) }.heap.layout_for_index(2);
    let mut encoded = unsafe { allocate_managed(context, empty_layout, &[RecordValue::Unit]) }?;
    for item in items.iter().rev() {
        let head_encoded = unsafe { allocate_short_string(context, item) }?;
        let heap = unsafe { heap_ref(pointer) };
        let head = heap
            .heap
            .import_reference(head_encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let tail = heap
            .heap
            .import_reference(encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let values = [RecordValue::Ref(head), RecordValue::Ref(tail)];
        encoded = unsafe { allocate_managed(context, cons_layout, &values) }?;
    }
    Ok(encoded)
}
