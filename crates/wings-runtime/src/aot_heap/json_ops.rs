//! Managed heap operations for canonical `json` values.
//!
//! A `json` value is immutable canonical JSON text stored in a string-layout
//! heap allocation, so most operations are byte-level scans or rebuilds over
//! that document. Nullable accessors materialize the `$Opt$` record schema the
//! compiler packs ahead of the operation arguments.

use super::json_codec::{JsonKind, canonicalize, escape_into};
use super::json_index::JsonWork;
use super::json_query::{
    array_from, array_item, array_push, as_bool, as_float, as_int, decode_string, entry_count,
    keys, object_get, object_set, render_float, render_int,
};
use super::ops::{heap_mut, heap_ref};
use super::strings::allocate_short_string;
use super::*;

mod scalar;

const MAX_WALK_ITEMS: usize = 4096;

unsafe fn with_work<T>(
    context: &mut ScalarContext,
    execute: impl FnOnce(&mut JsonWork<'_>) -> T,
) -> Result<T, u32> {
    let account = unsafe { heap_ref(context.heap_data.cast::<AotHeap>()) }
        .account()
        .clone();
    let mut work = JsonWork::new(context, account);
    let result = execute(&mut work);
    work.finish(result)
}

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

/// Retain immutable bytes across checkpoints, including collection on resume.
unsafe fn snapshot(context: &ScalarContext, encoded: i64) -> Result<Arc<[u8]>, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_mut(pointer) };
    let reference = heap
        .heap
        .import_reference(encoded as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    if let Some(shared) = heap
        .heap
        .share_bytes(reference, true)
        .map_err(|_| STATUS_INVALID_ROOT)?
    {
        return Ok(shared);
    }
    heap.heap
        .string_bytes(reference)
        .map(Arc::from)
        .map_err(|_| STATUS_INVALID_ROOT)
}

unsafe fn write_json(context: &mut ScalarContext, bytes: &[u8]) -> Result<u64, u32> {
    unsafe { allocate_short_string(context, bytes) }
}

/// Allocates the `$Opt$T` result record for a nullable accessor. `payload` is
/// the decoded payload when present; absent results write the type's default.
pub(super) unsafe fn write_opt(
    context: &mut ScalarContext,
    schema: i64,
    payload: Option<OptPayload>,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let index = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    let Some(named) = unsafe { heap_ref(pointer) }
        .named_layouts()
        .get(index)
        .copied()
    else {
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
            if payload_ty == wings_abi::ValueType::StringRef =>
        {
            Some(Value::Reference(reference))
        }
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
        (None, wings_abi::ValueType::BytesRef) => {
            let buffer = unsafe { super::ops::acquire_managed_buffer(context, 0) }?;
            let allocated = unsafe { super::bytes_ops::commit_buffer(context, pointer, buffer) }?;
            RecordValue::Ref(
                unsafe { heap_ref(pointer) }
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

pub(super) unsafe fn extend_array(context: &mut ScalarContext, values: &[u64]) -> Result<u64, u32> {
    use super::json_query::{append, check_child};
    let (&base, items) = values.split_first().ok_or(STATUS_INVALID_CONTROL)?;
    let original = unsafe { snapshot(context, base as i64) }?;
    if original.len() < 2 || super::json_codec::kind(&original) != JsonKind::Arr {
        return Err(STATUS_INVALID_ROOT);
    }
    let separators = items.len().saturating_sub(usize::from(original.len() == 2));
    let mut length = separators;
    let mut chars = separators;
    let heap = unsafe { heap_ref(context.heap_data.cast::<AotHeap>()) };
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
    if length > super::json_codec::MAX_JSON_BYTES {
        return Err(STATUS_INVALID_ROOT);
    }
    let mut buffer = unsafe { super::ops::acquire_managed_buffer(context, length) }?;
    let document = buffer.as_mut_vec();
    unsafe {
        with_work(context, |work| {
            append(document, &original[..original.len() - 1], work)
        })
    }?
    .map_err(|_| STATUS_INVALID_ROOT)?;
    for &item in items {
        let bytes = unsafe { snapshot(context, item as i64) }?;
        unsafe {
            with_work(context, |work| {
                check_child(&bytes, work)?;
                if document.len() > 1 {
                    document.push(b',');
                }
                append(document, &bytes, work)
            })
        }?
        .map_err(|_| STATUS_INVALID_ROOT)?;
    }
    document.push(b']');
    unsafe { super::strings::commit_string(context, buffer, chars) }
}

pub(super) unsafe fn pack_object(
    context: &mut ScalarContext,
    parts: &[[u64; 2]],
) -> Result<u64, u32> {
    let mut length = 2 + parts.len().saturating_sub(1) + 3 * parts.len();
    let mut chars = length;
    let heap = unsafe { heap_ref(context.heap_data.cast::<AotHeap>()) };
    for &[key, value] in parts {
        for encoded in [key, value] {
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
        return Err(wings_abi::STATUS_INVALID_STRING);
    }
    let mut buffer = unsafe { super::ops::acquire_managed_buffer(context, length) }?;
    let document = buffer.as_mut_vec();
    document.push(b'{');
    for &[key, value] in parts {
        let raw = unsafe { snapshot(context, key as i64) }?;
        let item = unsafe { snapshot(context, value as i64) }?;
        unsafe {
            with_work(context, |work| {
                use super::json_query::{append, check_child};
                check_child(&item, work)?;
                if document.len() > 1 {
                    document.push(b',');
                }
                document.push(b'"');
                for chunk in raw.chunks(256) {
                    work.checkpoint()?;
                    if chunk
                        .iter()
                        .any(|byte| matches!(byte, 0..=31 | b'"' | b'\\'))
                    {
                        return Err(());
                    }
                    document.extend_from_slice(chunk);
                }
                document.extend_from_slice(b"\":");
                append(document, &item, work)
            })
        }?
        .map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
    }
    document.push(b'}');
    unsafe { super::strings::commit_string(context, buffer, chars) }
}

unsafe fn lookup<'a>(
    context: &mut ScalarContext,
    id: u64,
    document: &'a [u8],
    key: &[u8],
) -> Result<Option<&'a [u8]>, u32> {
    if document.len() < 256 || document.first() != Some(&b'{') {
        return unsafe { with_work(context, |work| object_get(document, key, work)) };
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_mut(pointer) };
    let account = heap.account().clone();
    let mut cache = heap.ensure_cold().query.take().unwrap_or_default();
    let result = unsafe {
        with_work(context, |work| {
            cache.lookup(id, document, key, &account, work)
        })
    }?;
    unsafe { heap_mut(pointer) }.ensure_cold().query = Some(cache);
    Ok(result)
}

pub(super) unsafe fn scalar_call(
    context: &mut ScalarContext,
    argument: u64,
    output: *mut u64,
) -> u32 {
    if argument == 0 || argument != output as usize as u64 {
        return STATUS_INVALID_ROOT;
    }
    let scratch = output.cast::<[i64; 3]>();
    match unsafe { scalar::convert(context, *scratch) } {
        Ok((flags, value)) => {
            unsafe {
                *output.add(1) = value;
                *output = flags;
            }
            wings_abi::STATUS_OK
        }
        Err(status) => status,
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
            let raw = unsafe { snapshot(context, arguments[0]) }?;
            let mut document = Vec::with_capacity(raw.len() + 2);
            unsafe { with_work(context, |work| escape_into(&mut document, &raw, work)) }?
                .map_err(|_| STATUS_INVALID_STRING)?;
            unsafe { write_json(context, &document) }
        }
        HEAP_JSON_OBJECT => unsafe { write_json(context, b"{}") },
        HEAP_JSON_ARRAY => {
            let document = unsafe { collect_json_elements(context, arguments[0]) }?;
            unsafe { write_json(context, &document) }
        }
        HEAP_JSON_RENDER => {
            // Identity conversion: the canonical document already is a
            // string-layout allocation.
            let (reference, _) = unsafe { json_document(context, arguments[0]) }?;
            Ok(reference.encoded())
        }
        HEAP_JSON_LEN => {
            let bytes = unsafe { snapshot(context, arguments[0]) }?;
            unsafe { with_work(context, |work| entry_count(&bytes, work) as u64) }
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
            let text = unsafe { snapshot(context, arguments[1]) }?;
            let parsed = unsafe { with_work(context, |work| canonicalize(&text, work).ok()) }?;
            let payload = parsed.as_deref().map(OptPayload::Text);
            unsafe { write_opt(context, arguments[0], payload) }
        }
        HEAP_JSON_GET => {
            let key = unsafe { snapshot(context, arguments[2]) }?;
            let document = unsafe { snapshot(context, arguments[1]) }?;
            let found = unsafe { lookup(context, arguments[1] as u64, &document, &key) }?;
            let payload = found.map(OptPayload::Text);
            unsafe { write_opt(context, arguments[0], payload) }
        }
        HEAP_JSON_AT | HEAP_JSON_ITEM => {
            let index = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_ROOT)?;
            let document = unsafe { snapshot(context, arguments[1]) }?;
            let found = if document.first() == Some(&b'[') && document.len() > 16 {
                let pointer = context.heap_data.cast::<AotHeap>();
                let id = arguments[1] as u64;
                let heap = unsafe { heap_ref(pointer) };
                let mut cursor = heap
                    .cold
                    .as_ref()
                    .and_then(|cold| cold.query.as_ref())
                    .filter(|cache| cache.array == id)
                    .map_or((0, 1), |cache| cache.cursor);
                let result = unsafe {
                    with_work(context, |work| {
                        array_from(&document, index, &mut cursor, work)
                    })
                }?;
                let cache = unsafe { heap_mut(pointer) }
                    .ensure_cold()
                    .query
                    .get_or_insert_default();
                cache.array = id;
                cache.cursor = cursor;
                result
            } else {
                unsafe { with_work(context, |work| array_item(&document, index, work)) }?
            };
            if operation == HEAP_JSON_ITEM {
                return unsafe { write_json(context, found.ok_or(STATUS_INVALID_ROOT)?) };
            }
            let payload = found.map(OptPayload::Text);
            unsafe { write_opt(context, arguments[0], payload) }
        }
        HEAP_JSON_AS_STR => {
            let document = unsafe { snapshot(context, arguments[1]) }?;
            let raw = unsafe { with_work(context, |work| decode_string(&document, work)) }?;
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
            let document = unsafe { snapshot(context, arguments[0]) }?;
            let key = unsafe { snapshot(context, arguments[1]) }?;
            let value = unsafe { snapshot(context, arguments[2]) }?;
            let rebuilt =
                unsafe { with_work(context, |work| object_set(&document, &key, &value, work)) }?
                    .map_err(|_| STATUS_INVALID_ROOT)?;
            unsafe { write_json(context, &rebuilt) }
        }
        HEAP_JSON_PUSH => {
            let document = unsafe { snapshot(context, arguments[0]) }?;
            let value = unsafe { snapshot(context, arguments[1]) }?;
            let rebuilt =
                unsafe { with_work(context, |work| array_push(&document, &value, work)) }?
                    .map_err(|_| STATUS_INVALID_ROOT)?;
            unsafe { write_json(context, &rebuilt) }
        }
        HEAP_JSON_KEYS => {
            let document = unsafe { snapshot(context, arguments[0]) }?;
            let decoded = unsafe { with_work(context, |work| keys(&document, work)) }?;
            let mut keys = decoded.iter().rev();
            build_string_list(context, keys.len(), |context| {
                let item = keys.next().ok_or(STATUS_INVALID_ROOT)?;
                unsafe { allocate_short_string(context, item) }
            })
        }
        _ => Err(STATUS_INVALID_CONTROL),
    }
}

/// Copies canonical element documents out of a `[json]` typed list.
unsafe fn collect_json_elements(
    context: &mut ScalarContext,
    encoded_list: i64,
) -> Result<Vec<u8>, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_ref(pointer) };
    let mut current = heap
        .list_reference(encoded_list as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let mut document = vec![b'['];
    for index in 0..MAX_WALK_ITEMS {
        crate::execution::runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
        if heap
            .heap
            .has_layout(current, heap.heap.layout_for_index(0))
            .unwrap_or(false)
        {
            document.push(b']');
            return Ok(document);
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
        if index != 0 {
            document.push(b',');
        }
        if document.len() + bytes.len() + 1 > super::json_codec::MAX_JSON_BYTES {
            return Err(wings_abi::STATUS_INVALID_STRING);
        }
        current = match heap.heap.get(current, 1) {
            Ok(RecordValue::Ref(tail)) => tail,
            _ => return Err(STATUS_INVALID_ROOT),
        };
        let item = unsafe { snapshot(context, head.encoded() as i64) }?;
        unsafe {
            with_work(context, |work| {
                super::json_query::check_child(&item, work)?;
                super::json_query::append(&mut document, &item, work)
            })
        }?
        .map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
    }
    Err(STATUS_INVALID_ROOT)
}

pub(super) fn build_string_list(
    context: &mut ScalarContext,
    count: usize,
    mut next_back: impl FnMut(&mut ScalarContext) -> Result<u64, u32>,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let empty_layout = unsafe { heap_ref(pointer) }.heap.layout_for_index(0);
    let cons_layout = unsafe { heap_ref(pointer) }.heap.layout_for_index(2);
    let mut encoded = unsafe { allocate_managed(context, empty_layout, &[RecordValue::Unit]) }?;
    for _ in 0..count {
        let mut slots = [encoded, encoded];
        let frame = ShadowFrame {
            previous: context.roots,
            slots: slots.as_ptr(),
            count: 2,
        };
        context.roots = &frame;
        let result = (|| {
            slots[1] = next_back(context)?;
            let heap = unsafe { heap_ref(pointer) };
            let head = heap
                .heap
                .import_reference(slots[1])
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let tail = heap
                .heap
                .import_reference(encoded)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let values = [RecordValue::Ref(head), RecordValue::Ref(tail)];
            unsafe { allocate_managed(context, cons_layout, &values) }
        })();
        context.roots = frame.previous;
        encoded = result?;
    }
    Ok(encoded)
}
