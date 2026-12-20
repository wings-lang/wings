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
        let range = match function {
            Runtime::BytesStarts => &input[..pattern.len()],
            Runtime::BytesEnds => &input[input.len() - pattern.len()..],
            _ => input,
        };
        match scan.advance(range, pattern) {
            Scan::Found(_) => return Ok(1),
            Scan::Done => return Ok(0),
            Scan::Pending => {}
        }
    }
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
    let Some(len) = transcode(context, function, source, decode, |_| {})? else {
        return unsafe { write_opt(context, arguments[2], None) };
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
