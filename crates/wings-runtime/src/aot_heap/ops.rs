//! C ABI entry point (`heap_call`) and safe `HeapContext` dispatch for managed
//! record, bytes, string, map, JSON, list, and GC operations.

use wings_abi::{DecodedHeapOp, HeapOp};

use super::context::HeapContext;
use super::strings::{bytes_literal, equal_strings, scalar_to_string, string_call, string_literal};
use super::*;

#[inline]
unsafe fn read_triple_args(argument: u64) -> Result<[i64; 3], u32> {
    if argument == 0 {
        return Err(STATUS_INVALID_ROOT);
    }
    // SAFETY: Compiled triple-argument heap ops pass a valid stack-allocated `[i64; 3]`.
    Ok(unsafe { *(argument as usize as *const [i64; 3]) })
}

#[inline]
unsafe fn write_result(output: *mut u64, result: Result<u64, u32>) -> u32 {
    match result {
        Ok(value) => {
            // SAFETY: `heap_call` checked `output` is non-null and writable.
            unsafe { *output = value };
            STATUS_OK
        }
        Err(status) => status,
    }
}

fn byte_call(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    inplace: bool,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_abi::STATUS_INVALID_BYTES;
    let width = if matches!(operation, HeapOp::ReadI64Be | HeapOp::ReplaceI64Be) {
        8
    } else {
        1
    };
    let (length, source, index, value) = if operation == HeapOp::FillBytes {
        let length = usize::try_from(arguments[0])
            .ok()
            .filter(|length| *length <= crate::heap::MAX_BYTES)
            .ok_or(STATUS_INVALID_BYTES)?;
        let value = u8::try_from(arguments[1]).map_err(|_| STATUS_INVALID_BYTES)?;
        (length, None, 0, u64::from(value))
    } else {
        let heap = ctx.heap();
        // Codegen reads length and content bytes inline without publishing GC
        // roots, which is sound only while the read paths below neither
        // allocate nor checkpoint: GC is allocation-triggered, so any future
        // allocation in these branches could collect the very buffer the
        // caller dereferences. The debug assertions pin that invariant.
        let allocated_before = heap.heap.stats().allocated;
        let reference = heap
            .heap
            .import_reference(arguments[0] as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let bytes = heap
            .heap
            .bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if operation == HeapOp::BytesLen {
            debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
            return Ok(bytes.len() as u64);
        }
        let index = usize::try_from(arguments[1])
            .ok()
            .filter(|index| {
                index
                    .checked_add(width)
                    .is_some_and(|end| end <= bytes.len())
            })
            .ok_or(STATUS_INVALID_BYTES)?;
        if operation == HeapOp::ByteAt {
            debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
            return Ok(u64::from(bytes[index]));
        }
        if operation == HeapOp::ReadI64Be {
            let value: [u8; 8] = bytes[index..index + 8]
                .try_into()
                .map_err(|_| STATUS_INVALID_BYTES)?;
            debug_assert_eq!(heap.heap.stats().allocated, allocated_before);
            return Ok(i64::from_be_bytes(value) as u64);
        }
        let value = if operation == HeapOp::ReplaceI64Be {
            arguments[2] as u64
        } else {
            u64::from(u8::try_from(arguments[2]).map_err(|_| STATUS_INVALID_BYTES)?)
        };
        (bytes.len(), Some(reference), index, value)
    };
    if inplace && let Some(reference) = source {
        let heap = ctx.heap_mut();
        if heap.committed_ref() == Some(reference)
            && heap.incoming_mask == 0
            && heap.heap.stats().allocated == 1
            && heap.byte_undo_len() < super::MAX_BYTE_UNDOS
            && heap.try_prepare_byte_undo()
            && let Some(saved) = heap
                .heap
                .try_replace_bytes_in_place(reference, index, width, value)
        {
            heap.record_byte_undo(reference, index, width as u8, saved);
            return Ok(reference.encoded());
        }
    }
    let mut buffer = ctx.acquire_buffer(length)?;
    let total_chunks = length.div_ceil(256);
    if total_chunks > 0 {
        let first_batch = ctx.checkpoint_batch(total_chunks)?;
        if first_batch >= total_chunks {
            if let Some(source) = source {
                let bytes = ctx
                    .heap()
                    .heap
                    .bytes(source)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                buffer.as_mut_vec().extend_from_slice(bytes);
            } else {
                buffer.as_mut_vec().resize(length, value as u8);
            }
        } else {
            let mut end = first_batch.saturating_mul(256).min(length);
            if let Some(source) = source {
                let bytes = ctx
                    .heap()
                    .heap
                    .bytes(source)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                buffer.as_mut_vec().extend_from_slice(&bytes[..end]);
            } else {
                buffer.as_mut_vec().resize(end, value as u8);
            }
            let mut start = end;
            while start < length {
                let batch_chunks = ctx.checkpoint_batch((length - start).div_ceil(256))?;
                end = start
                    .saturating_add(batch_chunks.saturating_mul(256))
                    .min(length);
                if let Some(source) = source {
                    let bytes = ctx
                        .heap()
                        .heap
                        .bytes(source)
                        .map_err(|_| STATUS_INVALID_ROOT)?;
                    buffer.as_mut_vec().extend_from_slice(&bytes[start..end]);
                } else {
                    buffer.as_mut_vec().resize(end, value as u8);
                }
                start = end;
            }
        }
    }
    if source.is_some() {
        let data = buffer.as_mut_vec();
        if width == 8 {
            data[index..index + 8].copy_from_slice(&value.to_be_bytes());
        } else {
            data[index] = value as u8;
        }
    }
    ctx.commit_buffer(buffer)
}

unsafe fn handle_record_op(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    argument: u64,
) -> Result<u64, u32> {
    if argument == 0 {
        return Err(STATUS_INVALID_ROOT);
    }
    let arguments = argument as usize as *const u64;
    // SAFETY: Compiled record ops place schema index at word 0 of scratch.
    let schema = unsafe { *arguments };
    let named = usize::try_from(schema)
        .ok()
        .and_then(|index| ctx.heap().named_layouts().get(index))
        .copied()
        .ok_or(STATUS_INVALID_ROOT)?;
    if operation == HeapOp::RecordNew {
        let mut values = [RecordValue::Unit; wings_abi::MAX_RECORD_FIELDS];
        let heap = ctx.heap();
        for (index, value) in values[..named.count].iter_mut().enumerate() {
            // SAFETY: Scratch holds `named.count` field words after the schema header.
            let encoded = unsafe { *arguments.add(index + 1) } as i64;
            let ty = named.types[index];
            *value = if ty.is_reference() {
                RecordValue::Ref(heap.typed_reference(ty, encoded)?)
            } else if matches!(
                ty,
                wings_abi::ValueType::Pid | wings_abi::ValueType::RequestId
            ) && encoded >= 0
            {
                RecordValue::Int(encoded)
            } else if ty.accepts(encoded) {
                match ty {
                    wings_abi::ValueType::Int | wings_abi::ValueType::Float => {
                        RecordValue::Int(encoded)
                    }
                    wings_abi::ValueType::Bool => RecordValue::Bool(encoded != 0),
                    _ => RecordValue::Unit,
                }
            } else {
                return Err(STATUS_INVALID_ROOT);
            };
        }
        let layout = heap.heap.layout_for_index(named.layout_index);
        ctx.allocate_managed(layout, &values[..named.count])
    } else {
        // SAFETY: `HEAP_RECORD_FIELD` writes `[schema, reference, field]` into scratch.
        let (reference, field) = unsafe { (*arguments.add(1), *arguments.add(2)) };
        let index = usize::try_from(field).map_err(|_| STATUS_INVALID_ROOT)?;
        if index >= named.count {
            return Err(STATUS_INVALID_ROOT);
        }
        let heap = ctx.heap();
        let reference = heap.typed_reference(
            wings_abi::ValueType::RecordRef(schema as u16),
            reference as i64,
        )?;
        heap.heap
            .get(reference, index)
            .map(|value| match value {
                RecordValue::Int(value) => value as u64,
                RecordValue::Bool(value) => u64::from(value),
                RecordValue::Unit => 0,
                RecordValue::Ref(value) => value.encoded(),
            })
            .map_err(|_| STATUS_INVALID_ROOT)
    }
}

fn handle_fail_message(ctx: &mut HeapContext<'_>, argument: u64) -> Result<(), u32> {
    let heap = ctx.heap_mut();
    let reference = heap
        .heap
        .import_reference(argument)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let (bytes, _) = heap
        .heap
        .string_view(reference)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let text = std::str::from_utf8(bytes).map_err(|_| wings_abi::STATUS_INVALID_STRING)?;
    let mut len = text.len().min(wings_abi::MAX_FAULT_MESSAGE_BYTES);
    while len > 0 && !text.is_char_boundary(len) {
        len -= 1;
    }
    let message: Box<str> = Box::from(&text[..len]);
    heap.set_fault_message(message);
    Ok(())
}

unsafe fn handle_list_op(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    argument: u64,
    output: *mut u64,
) -> Result<u64, u32> {
    match operation {
        HeapOp::EmptyInts => {
            if let Some(reference) = ctx.heap().valid_cached_empty_list() {
                return Ok(reference.encoded());
            }
            let layout = ctx.heap().heap.layout_for_index(0);
            let value = ctx.allocate_managed(layout, &[RecordValue::Unit])?;
            let heap = ctx.heap_mut();
            let valid = heap.heap.import_reference(value).ok();
            heap.set_cached_empty_list_ref(valid);
            Ok(value)
        }
        HeapOp::PrependInt | HeapOp::PrependRef => {
            // SAFETY: Prepend callers pass the tail handle in `*output`.
            let tail_encoded = unsafe { *output };
            let (layout, values) = {
                let heap = ctx.heap();
                let tail = heap
                    .list_reference(tail_encoded)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                if operation == HeapOp::PrependInt {
                    (
                        heap.heap.layout_for_index(1),
                        [RecordValue::Int(argument as i64), RecordValue::Ref(tail)],
                    )
                } else {
                    let head = heap
                        .heap
                        .import_reference(argument)
                        .map_err(|_| STATUS_INVALID_ROOT)?;
                    (
                        heap.heap.layout_for_index(2),
                        [RecordValue::Ref(head), RecordValue::Ref(tail)],
                    )
                }
            };
            ctx.allocate_managed(layout, &values)
        }
        HeapOp::IntSliceAt => {
            let heap = ctx.heap();
            let reference = heap
                .heap
                .import_reference(argument)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let Some((bytes, start, length)) = heap
                .heap
                .int_slice_view(reference)
                .map_err(|_| STATUS_INVALID_ROOT)?
            else {
                return Err(STATUS_INVALID_ROOT);
            };
            // SAFETY: Slice-index callers store the offset in `*output`.
            let offset = unsafe { *output };
            if offset >= length as u64 || start + offset as usize >= bytes.len() / 8 {
                return Err(STATUS_INVALID_ROOT);
            }
            Ok(crate::heap::decode_int_slice_at(bytes, start + offset as usize) as u64)
        }
        HeapOp::HeadInt
        | HeapOp::TailInts
        | HeapOp::HeadRef
        | HeapOp::TailRefs
        | HeapOp::IsEmptyInts => {
            super::shared_transfer::handle_list_query(ctx, operation, argument)
        }
        _ => Err(STATUS_INVALID_CONTROL),
    }
}

/// C ABI entry point invoked by compiled Wings code for managed heap operations.
///
/// # Safety
/// `context` and `output` must be non-null aligned pointers valid for this call;
/// `context.heap_data` (when non-null) must point to the active actor's `AotHeap`,
/// and `argument` must obey the ABI contract of `operation`.
pub(crate) unsafe extern "C" fn heap_call(
    context: *mut ScalarContext,
    operation: u32,
    argument: u64,
    output: *mut u64,
) -> u32 {
    if context.is_null() || output.is_null() {
        return STATUS_INVALID_CONTROL;
    }
    // SAFETY: Caller passes a live mutable `ScalarContext` for this invocation.
    let context = unsafe { &mut *context };
    if context.heap_data.is_null() {
        return STATUS_INVALID_CONTROL;
    }
    // SAFETY: `context.heap_data` is non-null and exclusively owned on this thread.
    unsafe { AotHeap::sync_from_context_ptr(context) };
    // SAFETY: `heap_data` was verified non-null; `HeapContext` confines raw access.
    let status = match unsafe { HeapContext::new(context) } {
        // SAFETY: `heap_call` checked `output` is non-null and forwards `operation`'s ABI contract.
        Ok(mut ctx) => unsafe { heap_call_inner(&mut ctx, operation, argument, output) },
        Err(status) => status,
    };
    // SAFETY: Re-syncs cached inline-allocation pointers back into `ScalarContext`.
    unsafe { AotHeap::sync_to_context_ptr(context) };
    status
}

unsafe fn heap_call_inner(
    ctx: &mut HeapContext<'_>,
    operation: u32,
    argument: u64,
    output: *mut u64,
) -> u32 {
    let Ok(decoded) = DecodedHeapOp::try_from(operation) else {
        return STATUS_INVALID_CONTROL;
    };
    let (op, inplace) = match decoded {
        DecodedHeapOp::Stdlib(id) => {
            let Some(function) = wings_stdlib::Runtime::from_id(id) else {
                return STATUS_INVALID_CONTROL;
            };
            // SAFETY: Forwarded triple-argument scratch/output preconditions from `heap_call`.
            let arguments = match unsafe { read_triple_args(argument) } {
                Ok(args) => args,
                Err(status) => return status,
            };
            // SAFETY: `output` is non-null and writable.
            return unsafe {
                write_result(output, super::text_ops::call(ctx, function, arguments))
            };
        }
        DecodedHeapOp::BuiltIn { op, inplace } => (op, inplace),
    };
    match op {
        HeapOp::PackBytes | HeapOp::PackObject | HeapOp::JsonExtend => {
            // SAFETY: Forwarded ABI scratch/output preconditions from `heap_call`.
            unsafe { super::bytes_ops::pack_call(ctx, op, argument, output) }
        }
        HeapOp::EqualStrings => {
            // SAFETY: `read_triple_args` validates non-null scratch; `write_result` writes `*output`.
            unsafe {
                write_result(
                    output,
                    read_triple_args(argument).and_then(|args| equal_strings(ctx, args)),
                )
            }
        }
        HeapOp::RecordNew | HeapOp::RecordField => {
            // SAFETY: Forwarded record-op scratch/output preconditions from `heap_call`.
            unsafe { write_result(output, handle_record_op(ctx, op, argument)) }
        }
        HeapOp::FormatString => {
            // SAFETY: Forwarded format-string scratch/output preconditions from `heap_call`.
            unsafe {
                write_result(
                    output,
                    super::format::format_string(ctx, inplace, argument as usize),
                )
            }
        }
        HeapOp::StringFromBytes
        | HeapOp::StringBytes
        | HeapOp::StringLen
        | HeapOp::ConcatStrings
        | HeapOp::StringLiteral
        | HeapOp::StringAt
        | HeapOp::StringSlice => {
            // SAFETY: Forwarded triple-argument scratch/output preconditions from `heap_call`.
            let arguments = match unsafe { read_triple_args(argument) } {
                Ok(args) => args,
                Err(status) => return status,
            };
            if inplace && op == HeapOp::ConcatStrings {
                match super::format::try_concat_in_place(ctx, arguments) {
                    Ok(Some(value)) => {
                        // SAFETY: `output` is non-null and writable.
                        return unsafe { write_result(output, Ok(value)) };
                    }
                    Ok(None) => {}
                    Err(status) => return status,
                }
            }
            let result = if op == HeapOp::StringLiteral {
                // SAFETY: Compiled string literal passes a static `(ptr, len)` pair.
                unsafe { string_literal(ctx, arguments) }
            } else {
                string_call(ctx, op, arguments)
            };
            // SAFETY: `output` is non-null and writable.
            unsafe { write_result(output, result) }
        }
        HeapOp::BytesLiteral => {
            // SAFETY: Compiled bytes literal passes a static `(ptr, len)` pair in scratch.
            unsafe {
                write_result(
                    output,
                    read_triple_args(argument).and_then(|args| bytes_literal(ctx, args)),
                )
            }
        }
        HeapOp::IntToString | HeapOp::BoolToString | HeapOp::FloatToString => {
            // SAFETY: `output` is non-null and writable.
            unsafe { write_result(output, scalar_to_string(ctx, op, argument)) }
        }
        HeapOp::FillBytes
        | HeapOp::BytesLen
        | HeapOp::ByteAt
        | HeapOp::ReplaceByte
        | HeapOp::ReadI64Be
        | HeapOp::ReplaceI64Be => {
            // SAFETY: Forwarded triple-argument scratch/output preconditions.
            unsafe {
                write_result(
                    output,
                    read_triple_args(argument).and_then(|args| byte_call(ctx, op, inplace, args)),
                )
            }
        }
        HeapOp::BytesSlice | HeapOp::ConcatBytes => {
            // SAFETY: Forwarded triple-argument scratch/output preconditions.
            unsafe {
                write_result(
                    output,
                    read_triple_args(argument)
                        .and_then(|args| super::bytes_ops::bytes_slice_or_concat(ctx, op, args)),
                )
            }
        }
        HeapOp::MapEmpty => {
            // SAFETY: `output` is non-null and writable.
            unsafe { write_result(output, super::map_ops::map_empty(ctx, argument)) }
        }
        HeapOp::MapLen => {
            // SAFETY: `output` is non-null and writable.
            unsafe { write_result(output, super::map_ops::map_len(ctx, argument)) }
        }
        HeapOp::MapContains
        | HeapOp::MapGet
        | HeapOp::MapSet
        | HeapOp::MapRemove
        | HeapOp::MapKeyAt
        | HeapOp::MapValAt => {
            // SAFETY: Forwarded triple-argument scratch/output preconditions.
            unsafe {
                write_result(
                    output,
                    read_triple_args(argument)
                        .and_then(|args| super::map_ops::map_call(ctx, op, args, inplace)),
                )
            }
        }
        HeapOp::JsonScalar => {
            // SAFETY: Forwarded JSON scalar scratch/output preconditions.
            unsafe { super::json_ops::scalar_call(ctx, argument, output) }
        }
        HeapOp::JsonParse
        | HeapOp::JsonNull
        | HeapOp::JsonBool
        | HeapOp::JsonInt
        | HeapOp::JsonFloat
        | HeapOp::JsonStr
        | HeapOp::JsonRender
        | HeapOp::JsonArray
        | HeapOp::JsonObject
        | HeapOp::JsonGet
        | HeapOp::JsonAt
        | HeapOp::JsonAsStr
        | HeapOp::JsonAsInt
        | HeapOp::JsonAsFloat
        | HeapOp::JsonAsBool
        | HeapOp::JsonLen
        | HeapOp::JsonKind
        | HeapOp::JsonSet
        | HeapOp::JsonPush
        | HeapOp::JsonKeys
        | HeapOp::JsonItem => {
            let arguments = if argument == 0 {
                [0, 0, 0]
            } else {
                // SAFETY: Non-zero `argument` points to a compiled `[i64; 3]` scratch slot.
                unsafe { *(argument as usize as *const [i64; 3]) }
            };
            // SAFETY: `output` is non-null and writable.
            unsafe { write_result(output, super::json_ops::json_call(ctx, op, arguments)) }
        }
        HeapOp::FailMessage => {
            if let Err(status) = handle_fail_message(ctx, argument) {
                return status;
            }
            // SAFETY: `output` is non-null and writable.
            unsafe { *output = 0 };
            wings_abi::STATUS_FAILED
        }
        HeapOp::Collect => {
            if let Err(status) = ctx.collect_managed() {
                return status;
            }
            // SAFETY: `output` is non-null and writable.
            unsafe { *output = 0 };
            STATUS_OK
        }
        HeapOp::EmptyInts
        | HeapOp::PrependInt
        | HeapOp::PrependRef
        | HeapOp::IntSliceAt
        | HeapOp::HeadInt
        | HeapOp::TailInts
        | HeapOp::HeadRef
        | HeapOp::TailRefs
        | HeapOp::IsEmptyInts => {
            // SAFETY: Forwarded list-op preconditions on `output` and `ctx`.
            unsafe { write_result(output, handle_list_op(ctx, op, argument, output)) }
        }
    }
}
