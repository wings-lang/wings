use super::ops::{acquire_managed_buffer, heap_ref};
use super::strings::{commit_string, utf8_chunk_chars};
use super::*;
use crate::execution::runtime_checkpoint;
use crate::heap::{ByteBuffer, MAX_BYTES};
use wings_abi::STATUS_INVALID_STRING;
use wings_stdlib::Runtime;
use wings_stdlib::search::{Matches, Scan};

#[derive(Clone, Copy)]
struct Input {
    reference: HeapRef,
    len: usize,
}

impl Input {
    fn load(heap: &AotHeap, encoded: i64) -> Result<Self, u32> {
        let reference = heap
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let len = heap
            .heap
            .string_bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?
            .len();
        Ok(Self { reference, len })
    }

    fn bytes(self, heap: &AotHeap) -> Result<&[u8], u32> {
        heap.heap
            .string_bytes(self.reference)
            .map_err(|_| STATUS_INVALID_ROOT)
    }

    fn chunks(
        self,
        context: &mut ScalarContext,
        range: std::ops::Range<usize>,
        mut visit: impl FnMut(&str) -> Result<(), u32>,
    ) -> Result<(), u32> {
        let mut offset = range.start;
        while offset < range.end {
            runtime_checkpoint(context, true)?;
            let heap = unsafe { heap_ref(context.heap_data.cast()) };
            let end = (offset + 256).min(range.end);
            let data = self
                .bytes(heap)?
                .get(offset..end)
                .ok_or(STATUS_INVALID_ROOT)?;
            let (chunk, _) = utf8_chunk_chars(data, end < range.end)?;
            visit(chunk)?;
            offset += chunk.len();
        }
        Ok(())
    }
}

fn next(
    context: &mut ScalarContext,
    source: Input,
    pattern: Input,
    search: &mut Matches,
) -> Result<Option<usize>, u32> {
    loop {
        runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(context.heap_data.cast()) };
        match search.advance(source.bytes(heap)?, pattern.bytes(heap)?) {
            Scan::Found(offset) => return Ok(Some(offset)),
            Scan::Done => return Ok(None),
            Scan::Pending => {}
        }
    }
}

fn count_matches(
    context: &mut ScalarContext,
    source: Input,
    pattern: Input,
    limit: usize,
) -> Result<usize, u32> {
    let mut count = 0;
    let mut search = Matches::default();
    while next(context, source, pattern, &mut search)?.is_some() {
        count += 1;
        if count > limit {
            return Err(STATUS_INVALID_STRING);
        }
    }
    Ok(count)
}

fn append(
    context: &mut ScalarContext,
    buffer: &mut ByteBuffer,
    source: Input,
    range: std::ops::Range<usize>,
) -> Result<usize, u32> {
    let mut scalars = 0;
    source.chunks(context, range, |chunk| {
        scalars += chunk.chars().count();
        buffer.as_mut_vec().extend_from_slice(chunk.as_bytes());
        Ok(())
    })?;
    Ok(scalars)
}

fn replace(
    context: &mut ScalarContext,
    source: Input,
    pattern: Input,
    replacement: Input,
) -> Result<u64, u32> {
    let limit = (MAX_BYTES - source.len)
        .checked_div(replacement.len.saturating_sub(pattern.len))
        .unwrap_or(MAX_BYTES);
    let count = count_matches(context, source, pattern, limit)?;
    let len = source.len - count * pattern.len + count * replacement.len;
    let mut result = unsafe { acquire_managed_buffer(context, len) }?;
    let mut cursor = 0;
    let mut scalars = 0;
    let mut search = Matches::default();
    while let Some(offset) = next(context, source, pattern, &mut search)? {
        scalars += append(context, &mut result, source, cursor..offset)?;
        scalars += append(context, &mut result, replacement, 0..replacement.len)?;
        cursor = offset + pattern.len;
    }
    scalars += append(context, &mut result, source, cursor..source.len)?;
    unsafe { commit_string(context, result, scalars) }
}

fn convert_case(
    context: &mut ScalarContext,
    source: Input,
    case: wings_stdlib::text::Case,
) -> Result<u64, u32> {
    let mut len = 0;
    let mut scalars = 0;
    let mut changed = false;
    source.chunks(context, 0..source.len, |chunk| {
        let (chunk_bytes, chunk_scalars, chunk_changed) =
            wings_stdlib::text::inspect_case_chunk(case, chunk);
        len += chunk_bytes;
        scalars += chunk_scalars;
        changed |= chunk_changed;
        if len > MAX_BYTES {
            Err(STATUS_INVALID_STRING)
        } else {
            Ok(())
        }
    })?;
    if !changed {
        return Ok(source.reference.encoded());
    }
    let mut buffer = unsafe { acquire_managed_buffer(context, len) }?;
    source.chunks(context, 0..source.len, |chunk| {
        wings_stdlib::text::write_case_chunk(case, chunk, |part| {
            buffer.as_mut_vec().extend_from_slice(part);
        });
        Ok(())
    })?;
    unsafe { commit_string(context, buffer, scalars) }
}

fn split(context: &mut ScalarContext, source: Input, pattern: Input) -> Result<u64, u32> {
    let count = count_matches(context, source, pattern, 1023)?;
    let mut offsets = unsafe { acquire_managed_buffer(context, count * 4) }?;
    let mut search = Matches::default();
    while let Some(offset) = next(context, source, pattern, &mut search)? {
        offsets
            .as_mut_vec()
            .extend_from_slice(&(offset as u32).to_ne_bytes());
    }
    let mut end = source.len;
    let mut positions = offsets.as_slice().as_chunks::<4>().0.iter().rev();
    super::json_ops::build_string_list(context, count + 1, |context| {
        let offset = positions
            .next()
            .map(|&bytes| u32::from_ne_bytes(bytes) as usize);
        let start = offset.map_or(0, |position| position + pattern.len);
        let mut buffer = unsafe { acquire_managed_buffer(context, end - start) }?;
        let scalars = append(context, &mut buffer, source, start..end)?;
        end = offset.unwrap_or(0);
        unsafe { commit_string(context, buffer, scalars) }
    })
}

fn copy_bytes_chunked(
    context: &mut ScalarContext,
    buffer: &mut ByteBuffer,
    reference: HeapRef,
    len: usize,
) -> Result<(), u32> {
    let mut offset = 0;
    while offset < len {
        let batch_chunks =
            crate::execution::runtime_checkpoint_batch(context, (len - offset).div_ceil(256))?;
        let end = offset
            .saturating_add(batch_chunks.saturating_mul(256))
            .min(len);
        let heap = unsafe { heap_ref(context.heap_data.cast()) };
        let data = heap
            .heap
            .string_bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        buffer.as_mut_vec().extend_from_slice(&data[offset..end]);
        offset = end;
    }
    Ok(())
}

fn join_strings(
    context: &mut ScalarContext,
    encoded_list: i64,
    separator: Input,
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let list_head = unsafe { heap_ref(pointer) }
        .list_reference(encoded_list as u64)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let sep_scalars = unsafe { heap_ref(pointer) }
        .heap
        .string_view(separator.reference)
        .map_err(|_| STATUS_INVALID_ROOT)?
        .1;

    let mut count = 0usize;
    let mut total_bytes = 0usize;
    let mut total_scalars = 0usize;
    let mut first_item: Option<HeapRef> = None;
    let mut current = list_head;
    loop {
        runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
        if heap
            .heap
            .has_layout(current, heap.heap.layout_for_index(0))
            .unwrap_or(false)
        {
            break;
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
        let (bytes, scalars) = heap
            .heap
            .string_view(head)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if count == 0 {
            first_item = Some(head);
        } else {
            total_bytes = total_bytes
                .checked_add(separator.len)
                .filter(|len| *len <= MAX_BYTES)
                .ok_or(STATUS_INVALID_STRING)?;
            total_scalars = total_scalars.saturating_add(sep_scalars);
        }
        total_bytes = total_bytes
            .checked_add(bytes.len())
            .filter(|len| *len <= MAX_BYTES)
            .ok_or(STATUS_INVALID_STRING)?;
        total_scalars = total_scalars.saturating_add(scalars);
        count += 1;
        current = match heap.heap.get(current, 1) {
            Ok(RecordValue::Ref(tail)) => tail,
            _ => return Err(STATUS_INVALID_ROOT),
        };
    }

    if count == 0 {
        let buffer = unsafe { acquire_managed_buffer(context, 0) }?;
        return unsafe { commit_string(context, buffer, 0) };
    }
    if count == 1 {
        return Ok(first_item.ok_or(STATUS_INVALID_ROOT)?.encoded());
    }

    let mut buffer = unsafe { acquire_managed_buffer(context, total_bytes) }?;
    let mut current = list_head;
    let mut written = 0usize;
    while written < count {
        runtime_checkpoint(context, true)?;
        if written > 0 && separator.len > 0 {
            copy_bytes_chunked(context, &mut buffer, separator.reference, separator.len)?;
        }
        let (head, item_len, next_node) = {
            let heap = unsafe { heap_ref(pointer) };
            let head = match heap.heap.get(current, 0) {
                Ok(RecordValue::Ref(reference)) => reference,
                _ => return Err(STATUS_INVALID_ROOT),
            };
            let item_len = heap
                .heap
                .string_bytes(head)
                .map_err(|_| STATUS_INVALID_ROOT)?
                .len();
            let next_node = match heap.heap.get(current, 1) {
                Ok(RecordValue::Ref(tail)) => tail,
                _ => return Err(STATUS_INVALID_ROOT),
            };
            (head, item_len, next_node)
        };
        if item_len > 0 {
            copy_bytes_chunked(context, &mut buffer, head, item_len)?;
        }
        current = next_node;
        written += 1;
    }
    unsafe { commit_string(context, buffer, total_scalars) }
}

fn starts_or_ends_with(
    context: &mut ScalarContext,
    source: Input,
    pattern: Input,
    starts: bool,
) -> Result<u64, u32> {
    if pattern.len == 0 {
        return Ok(1);
    }
    if pattern.len > source.len {
        return Ok(0);
    }
    let base = if starts { 0 } else { source.len - pattern.len };
    let mut offset = 0usize;
    while offset < pattern.len {
        runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(context.heap_data.cast()) };
        let input = source.bytes(heap)?;
        let pat = pattern.bytes(heap)?;
        let end = (offset + 256).min(pattern.len);
        if input[base + offset..base + end] != pat[offset..end] {
            return Ok(0);
        }
        offset = end;
    }
    Ok(1)
}

fn check_optional(heap: &AotHeap, schema: i64, expected: wings_abi::ValueType) -> Result<(), u32> {
    let schema_idx = usize::try_from(schema).map_err(|_| STATUS_INVALID_ROOT)?;
    if !heap.named_layouts().get(schema_idx).is_some_and(|layout| {
        layout.count == 2
            && layout.types[0] == wings_abi::ValueType::Bool
            && layout.types[1] == expected
    }) {
        return Err(STATUS_INVALID_ROOT);
    }
    Ok(())
}

fn strip_affix(
    context: &mut ScalarContext,
    source: Input,
    pattern: Input,
    prefix: bool,
    schema: i64,
) -> Result<u64, u32> {
    use super::json_ops::{OptPayload, write_opt};
    let pointer = context.heap_data.cast();
    check_optional(
        unsafe { heap_ref(pointer) },
        schema,
        wings_abi::ValueType::StringRef,
    )?;
    if starts_or_ends_with(context, source, pattern, prefix)? == 0 {
        return unsafe { write_opt(context, schema, None) };
    }
    let value = if pattern.len == 0 {
        source.reference
    } else {
        let len = source.len - pattern.len;
        let start = if prefix { pattern.len } else { 0 };
        let mut buffer = unsafe { acquire_managed_buffer(context, len) }?;
        let scalars = append(context, &mut buffer, source, start..start + len)?;
        let encoded = unsafe { commit_string(context, buffer, scalars) }?;
        unsafe { heap_ref(pointer) }
            .heap
            .import_reference(encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?
    };
    unsafe { write_opt(context, schema, Some(OptPayload::String(value))) }
}

fn string_index_of(
    context: &mut ScalarContext,
    source: Input,
    pattern: Input,
    schema: i64,
) -> Result<u64, u32> {
    check_optional(
        unsafe { heap_ref(context.heap_data.cast()) },
        schema,
        wings_abi::ValueType::Int,
    )?;
    if pattern.len == 0 {
        return unsafe {
            super::json_ops::write_opt(
                context,
                schema,
                Some(super::json_ops::OptPayload::Scalar(0)),
            )
        };
    }
    if pattern.len > source.len {
        return unsafe { super::json_ops::write_opt(context, schema, None) };
    }
    let Some(byte_offset) = next(context, source, pattern, &mut Matches::default())? else {
        return unsafe { super::json_ops::write_opt(context, schema, None) };
    };
    let total_chars = unsafe { heap_ref(context.heap_data.cast()) }
        .heap
        .string_char_len(source.reference)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let scalar_index = if total_chars == source.len {
        byte_offset
    } else {
        let mut count = 0usize;
        source.chunks(context, 0..byte_offset, |chunk| {
            count += chunk.chars().count();
            Ok(())
        })?;
        count
    };
    unsafe {
        super::json_ops::write_opt(
            context,
            schema,
            Some(super::json_ops::OptPayload::Scalar(scalar_index as i64)),
        )
    }
}

pub(super) unsafe fn call(
    context: &mut ScalarContext,
    function: Runtime,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    use wings_stdlib::number;
    match function {
        Runtime::Hex
        | Runtime::Base64
        | Runtime::Url
        | Runtime::FromHex
        | Runtime::FromBase64
        | Runtime::FromUrl
        | Runtime::BytesContains
        | Runtime::BytesStarts
        | Runtime::BytesEnds
        | Runtime::BytesIndexOf
        | Runtime::BytesTryToStr => unsafe { super::encoding::call(context, function, arguments) },
        Runtime::FloatIsFinite => Ok(u64::from(f64::from_bits(arguments[0] as u64).is_finite())),
        Runtime::Join => {
            let sep = Input::load(unsafe { heap_ref(context.heap_data.cast()) }, arguments[1])?;
            join_strings(context, arguments[0], sep)
        }
        Runtime::IntAbs | Runtime::IntMin | Runtime::IntMax | Runtime::IntClamp => {
            number::integer(function, arguments)
                .map(|value| value as u64)
                .ok_or(wings_abi::STATUS_OVERFLOW)
        }
        Runtime::FloatAbs | Runtime::FloatMin | Runtime::FloatMax | Runtime::FloatClamp => {
            number::float(function, arguments.map(|word| f64::from_bits(word as u64)))
                .map(f64::to_bits)
                .ok_or(wings_abi::STATUS_OVERFLOW)
        }
        Runtime::IntCheckedAdd | Runtime::IntCheckedMul => {
            check_optional(
                unsafe { heap_ref(context.heap_data.cast()) },
                arguments[2],
                wings_abi::ValueType::Int,
            )?;
            let result = number::integer(function, arguments);
            unsafe {
                super::json_ops::write_opt(
                    context,
                    arguments[2],
                    result.map(super::json_ops::OptPayload::Scalar),
                )
            }
        }
        Runtime::ParseInt | Runtime::ParseRadix | Runtime::ParseFloat => {
            runtime_checkpoint(context, true)?;
            let heap = unsafe { heap_ref(context.heap_data.cast()) };
            let input = Input::load(heap, arguments[0])?.bytes(heap)?;
            let schema = usize::try_from(arguments[2]).map_err(|_| STATUS_INVALID_ROOT)?;
            let layout = heap
                .named_layouts()
                .get(schema)
                .ok_or(STATUS_INVALID_ROOT)?;
            let number = match (function, layout.types[1]) {
                (Runtime::ParseInt, wings_abi::ValueType::Int) => number::parse_integer(input),
                (Runtime::ParseRadix, wings_abi::ValueType::Int) => {
                    number::parse_radix(input, arguments[1])
                }
                (Runtime::ParseFloat, wings_abi::ValueType::Float) => {
                    number::parse_float(input).map(|value| value.to_bits() as i64)
                }
                _ => return Err(STATUS_INVALID_ROOT),
            };
            unsafe {
                super::json_ops::write_opt(
                    context,
                    arguments[2],
                    number.map(super::json_ops::OptPayload::Scalar),
                )
            }
        }
        Runtime::Trim
        | Runtime::TrimStart
        | Runtime::TrimEnd
        | Runtime::StripPrefix
        | Runtime::StripSuffix
        | Runtime::Contains
        | Runtime::Lowercase
        | Runtime::Uppercase
        | Runtime::ByteLen
        | Runtime::StartsWith
        | Runtime::EndsWith
        | Runtime::IndexOf
        | Runtime::Split
        | Runtime::Replace => unsafe { text_call(context, function, arguments) },
    }
}

unsafe fn text_call(
    context: &mut ScalarContext,
    function: Runtime,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast();
    let source = Input::load(unsafe { heap_ref(pointer) }, arguments[0])?;
    match function {
        Runtime::Trim | Runtime::TrimStart | Runtime::TrimEnd => unsafe {
            super::strings::string_call(
                context,
                wings_abi::HEAP_STDLIB_BASE + function as u32,
                arguments,
            )
        },
        Runtime::Lowercase => convert_case(context, source, wings_stdlib::text::Case::Lower),
        Runtime::Uppercase => convert_case(context, source, wings_stdlib::text::Case::Upper),
        Runtime::ByteLen => Ok(source.len as u64),
        Runtime::StartsWith | Runtime::EndsWith => {
            let pattern = Input::load(unsafe { heap_ref(pointer) }, arguments[1])?;
            starts_or_ends_with(context, source, pattern, function == Runtime::StartsWith)
        }
        Runtime::StripPrefix | Runtime::StripSuffix => {
            let pattern = Input::load(unsafe { heap_ref(pointer) }, arguments[1])?;
            strip_affix(
                context,
                source,
                pattern,
                function == Runtime::StripPrefix,
                arguments[2],
            )
        }
        Runtime::IndexOf => {
            let pattern = Input::load(unsafe { heap_ref(pointer) }, arguments[1])?;
            string_index_of(context, source, pattern, arguments[2])
        }
        Runtime::Contains | Runtime::Replace | Runtime::Split => {
            let pattern = Input::load(unsafe { heap_ref(pointer) }, arguments[1])?;
            if function == Runtime::Contains {
                return Ok(u64::from(
                    pattern.len == 0
                        || next(context, source, pattern, &mut Matches::default())?.is_some(),
                ));
            }
            if pattern.len == 0 {
                return Err(STATUS_INVALID_STRING);
            }
            if function == Runtime::Split {
                return split(context, source, pattern);
            }
            let replacement = Input::load(unsafe { heap_ref(pointer) }, arguments[2])?;
            replace(context, source, pattern, replacement)
        }
        _ => Err(STATUS_INVALID_CONTROL),
    }
}
