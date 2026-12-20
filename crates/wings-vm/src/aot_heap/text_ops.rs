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

fn lowercase(context: &mut ScalarContext, source: Input) -> Result<u64, u32> {
    let mut len = 0;
    let mut scalars = 0;
    source.chunks(context, 0..source.len, |chunk| {
        for scalar in chunk.chars().flat_map(char::to_lowercase) {
            len += scalar.len_utf8();
            scalars += 1;
        }
        if len > MAX_BYTES {
            Err(STATUS_INVALID_STRING)
        } else {
            Ok(())
        }
    })?;
    let mut buffer = unsafe { acquire_managed_buffer(context, len) }?;
    source.chunks(context, 0..source.len, |chunk| {
        for scalar in chunk.chars().flat_map(char::to_lowercase) {
            let mut encoded = [0; 4];
            buffer
                .as_mut_vec()
                .extend_from_slice(scalar.encode_utf8(&mut encoded).as_bytes());
        }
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
    let mut positions = offsets.as_slice().rchunks_exact(4);
    super::json_ops::build_string_list(context, count + 1, |context| {
        let offset = match positions.next() {
            Some(&[first, second, third, fourth]) => {
                Some(u32::from_ne_bytes([first, second, third, fourth]) as usize)
            }
            _ => None,
        };
        let start = offset.map_or(0, |position| position + pattern.len);
        let mut buffer = unsafe { acquire_managed_buffer(context, end - start) }?;
        let scalars = append(context, &mut buffer, source, start..end)?;
        end = offset.unwrap_or(0);
        unsafe { commit_string(context, buffer, scalars) }
    })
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
        | Runtime::BytesEnds => unsafe { super::encoding::call(context, function, arguments) },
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
        Runtime::ParseInt | Runtime::ParseFloat => {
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
        | Runtime::Contains
        | Runtime::Lowercase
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
        Runtime::Trim => unsafe {
            super::strings::string_call(
                context,
                wings_abi::HEAP_STDLIB_BASE + function as u32,
                arguments,
            )
        },
        Runtime::Lowercase => lowercase(context, source),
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
