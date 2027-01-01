use wings_abi::ValueType;
use wings_ir::{Comparison, Instruction, Operation, Operator};
use wings_stdlib::{Runtime, encoding, number, text};

pub(super) enum Folded {
    Int(i64),
    Float(f64),
    String(String),
    Bytes(Vec<u8>),
}

const MAX_LITERAL_BYTES: usize = 65536;

fn string_literal(instructions: &[Instruction], register: usize) -> Option<&str> {
    match &instructions.get(register)?.operation {
        Operation::StringLiteral(text) => Some(text),
        _ => None,
    }
}

fn bytes_literal(instructions: &[Instruction], register: usize) -> Option<&[u8]> {
    match &instructions.get(register)?.operation {
        Operation::BytesLiteral(bytes) => Some(bytes),
        _ => None,
    }
}

pub(super) fn fold_operation(
    instructions: &[Instruction],
    index: usize,
    known: &[Option<i64>],
    float_known: &[Option<f64>],
) -> Option<Folded> {
    let instruction = &instructions[index];
    match &instruction.operation {
        Operation::Negate(operand) => {
            if instructions[*operand].ty == ValueType::Float {
                let value = (*float_known.get(*operand)?)?;
                (!value.is_nan()).then_some(Folded::Float(-value))
            } else {
                known[*operand].and_then(i64::checked_neg).map(Folded::Int)
            }
        }
        Operation::Binary(operator, left, right) => {
            if instructions[*left].ty == ValueType::Float {
                let left = (*float_known.get(*left)?)?;
                let right = (*float_known.get(*right)?)?;
                if left.is_nan() || right.is_nan() {
                    return None;
                }
                let result = match operator {
                    Operator::Add => left + right,
                    Operator::Subtract => left - right,
                    Operator::Multiply => left * right,
                    Operator::Divide => left / right,
                    _ => return None,
                };
                (!result.is_nan()).then_some(Folded::Float(result))
            } else {
                let left = (*known.get(*left)?)?;
                let right = (*known.get(*right)?)?;
                let value = match operator {
                    Operator::Add => left.checked_add(right)?,
                    Operator::Subtract => left.checked_sub(right)?,
                    Operator::Multiply => left.checked_mul(right)?,
                    Operator::Divide => {
                        if right == 0 || (left == i64::MIN && right == -1) {
                            return None;
                        }
                        left.checked_div(right)?
                    }
                    Operator::Remainder => {
                        if right == 0 || (left == i64::MIN && right == -1) {
                            return None;
                        }
                        left.checked_rem(right)?
                    }
                    Operator::BitAnd => left & right,
                    Operator::BitOr => left | right,
                    Operator::BitXor => left ^ right,
                    Operator::Shl if (0..64).contains(&right) => left.wrapping_shl(right as u32),
                    Operator::Shr if (0..64).contains(&right) => left.wrapping_shr(right as u32),
                    _ => return None,
                };
                Some(Folded::Int(value))
            }
        }
        Operation::Compare(comparison, left, right) => {
            if instructions[*left].ty == ValueType::Float {
                let left_value = (*float_known.get(*left)?)?;
                let right_value = (*float_known.get(*right)?)?;
                let result = match comparison {
                    Comparison::Equal => left_value == right_value,
                    Comparison::NotEqual => left_value != right_value,
                    Comparison::Less => left_value < right_value,
                    Comparison::LessEqual => left_value <= right_value,
                    Comparison::Greater => left_value > right_value,
                    Comparison::GreaterEqual => left_value >= right_value,
                };
                Some(Folded::Int(i64::from(result)))
            } else if left == right {
                let result = matches!(
                    comparison,
                    Comparison::Equal | Comparison::LessEqual | Comparison::GreaterEqual
                );
                Some(Folded::Int(i64::from(result)))
            } else {
                let left = (*known.get(*left)?)?;
                let right = (*known.get(*right)?)?;
                let result = match comparison {
                    Comparison::Equal => left == right,
                    Comparison::NotEqual => left != right,
                    Comparison::Less => left < right,
                    Comparison::LessEqual => left <= right,
                    Comparison::Greater => left > right,
                    Comparison::GreaterEqual => left >= right,
                };
                Some(Folded::Int(i64::from(result)))
            }
        }
        Operation::IntToFloat(operand) => {
            (*known.get(*operand)?).map(|value| Folded::Float(value as f64))
        }
        Operation::FloatToInt(operand) => {
            let value = (*float_known.get(*operand)?)?;
            let lower = -9_223_372_036_854_775_808.0_f64;
            let upper = 9_223_372_036_854_775_808.0_f64;
            if value.is_nan() || !(value >= lower && value < upper) {
                return None;
            }
            Some(Folded::Int(value.trunc() as i64))
        }
        Operation::IntToString(operand) => {
            (*known.get(*operand)?).map(|value| Folded::String(value.to_string()))
        }
        Operation::BoolToString(operand) => match (*known.get(*operand)?)? {
            0 => Some(Folded::String("false".to_owned())),
            1 => Some(Folded::String("true".to_owned())),
            _ => None,
        },
        Operation::FloatToString(operand) => {
            let value = (*float_known.get(*operand)?)?;
            let mut rendered = [0u8; 40];
            let text = number::format_f64(value, &mut rendered);
            let text = std::str::from_utf8(text).ok()?;
            (!text.is_empty() && text.len() <= MAX_LITERAL_BYTES)
                .then(|| Folded::String(text.to_owned()))
        }
        Operation::IsEmptyInts(value) => match instructions[*value].operation {
            Operation::EmptyInts => Some(Folded::Int(1)),
            Operation::PrependInt(_, _) | Operation::PrependRef(_, _) => Some(Folded::Int(0)),
            _ => None,
        },
        Operation::StringLen(source) => string_literal(instructions, *source)
            .map(|text| Folded::Int(text.chars().count() as i64)),
        Operation::EqualStrings(left, right) => {
            if left == right {
                Some(Folded::Int(1))
            } else {
                let left = string_literal(instructions, *left)?;
                let right = string_literal(instructions, *right)?;
                Some(Folded::Int(i64::from(left == right)))
            }
        }
        Operation::StringAt(source, index) => {
            let text = string_literal(instructions, *source)?;
            let index = usize::try_from((*known.get(*index)?)?).ok()?;
            text.chars()
                .nth(index)
                .map(|ch| Folded::Int(i64::from(ch as u32)))
        }
        Operation::StringSlice([source, start, length]) => {
            let text = string_literal(instructions, *source)?;
            let start = usize::try_from((*known.get(*start)?)?).ok()?;
            let length = usize::try_from((*known.get(*length)?)?).ok()?;
            let end = start.checked_add(length)?;
            let chars: Vec<char> = text.chars().collect();
            if end > chars.len() {
                return None;
            }
            let result: String = chars[start..end].iter().collect();
            (result.len() <= MAX_LITERAL_BYTES).then_some(Folded::String(result))
        }
        Operation::ConcatStrings(left, right) => {
            let left = string_literal(instructions, *left)?;
            let right = string_literal(instructions, *right)?;
            let length = left.len().checked_add(right.len())?;
            (length <= MAX_LITERAL_BYTES).then(|| Folded::String(format!("{left}{right}")))
        }
        Operation::StringFromBytes(value) => {
            let bytes = bytes_literal(instructions, *value)?;
            if bytes.len() > MAX_LITERAL_BYTES {
                return None;
            }
            std::str::from_utf8(bytes)
                .ok()
                .map(|text| Folded::String(text.to_owned()))
        }
        Operation::StringBytes(value) => {
            string_literal(instructions, *value).map(|text| Folded::Bytes(text.as_bytes().to_vec()))
        }
        Operation::FillBytes(length, value) => {
            let length = usize::try_from((*known.get(*length)?)?).ok()?;
            let value = u8::try_from((*known.get(*value)?)?).ok()?;
            (length <= MAX_LITERAL_BYTES).then(|| Folded::Bytes(vec![value; length]))
        }
        Operation::BytesLen(source) => {
            bytes_literal(instructions, *source).map(|bytes| Folded::Int(bytes.len() as i64))
        }
        Operation::ByteAt(source, offset) | Operation::ReadI64Be(source, offset) => {
            let word = matches!(instruction.operation, Operation::ReadI64Be(..));
            let bytes = bytes_literal(instructions, *source)?;
            let start = usize::try_from((*known.get(*offset)?)?).ok()?;
            let end = start.checked_add(if word { 8 } else { 1 })?;
            let slice = bytes.get(start..end)?;
            if word {
                Some(Folded::Int(i64::from_be_bytes(slice.try_into().ok()?)))
            } else {
                Some(Folded::Int(i64::from(slice[0])))
            }
        }
        Operation::ReplaceByte([source, index, value]) => {
            let bytes = bytes_literal(instructions, *source)?;
            let index = usize::try_from((*known.get(*index)?)?).ok()?;
            let value = u8::try_from((*known.get(*value)?)?).ok()?;
            if index >= bytes.len() {
                return None;
            }
            let mut result = bytes.to_vec();
            result[index] = value;
            Some(Folded::Bytes(result))
        }
        Operation::ReplaceI64Be([source, index, value]) => {
            let bytes = bytes_literal(instructions, *source)?;
            let index = usize::try_from((*known.get(*index)?)?).ok()?;
            let value = (*known.get(*value)?)?;
            let end = index.checked_add(8)?;
            if end > bytes.len() {
                return None;
            }
            let mut result = bytes.to_vec();
            result[index..end].copy_from_slice(&value.to_be_bytes());
            Some(Folded::Bytes(result))
        }
        Operation::BytesSlice([source, start, length]) => {
            let bytes = bytes_literal(instructions, *source)?;
            let start = usize::try_from((*known.get(*start)?)?).ok()?;
            let length = usize::try_from((*known.get(*length)?)?).ok()?;
            let end = start.checked_add(length)?;
            if end > bytes.len() {
                return None;
            }
            Some(Folded::Bytes(bytes[start..end].to_vec()))
        }
        Operation::ConcatBytes(left, right) => {
            let left = bytes_literal(instructions, *left)?;
            let right = bytes_literal(instructions, *right)?;
            let length = left.len().checked_add(right.len())?;
            if length > MAX_LITERAL_BYTES {
                return None;
            }
            let mut result = Vec::with_capacity(length);
            result.extend_from_slice(left);
            result.extend_from_slice(right);
            Some(Folded::Bytes(result))
        }
        Operation::Stdlib {
            function,
            arguments,
        } => fold_stdlib(*function, arguments, known, float_known, instructions),
        _ => None,
    }
}

fn fold_stdlib(
    function: Runtime,
    arguments: &[usize],
    known: &[Option<i64>],
    float_known: &[Option<f64>],
    instructions: &[Instruction],
) -> Option<Folded> {
    let int_arg = |position: usize| -> Option<i64> {
        known.get(*arguments.get(position)?).copied().flatten()
    };
    let float_arg = |position: usize| -> Option<f64> {
        float_known
            .get(*arguments.get(position)?)
            .copied()
            .flatten()
    };
    let string_arg = |position: usize| -> Option<&str> {
        string_literal(instructions, *arguments.get(position)?)
    };
    let bytes_arg = |position: usize| -> Option<&[u8]> {
        bytes_literal(instructions, *arguments.get(position)?)
    };
    match function {
        Runtime::IntAbs => {
            let value = int_arg(0)?;
            number::integer(function, [value, 0, 0]).map(Folded::Int)
        }
        Runtime::IntMin | Runtime::IntMax => {
            let value = int_arg(0)?;
            let first = int_arg(1)?;
            number::integer(function, [value, first, 0]).map(Folded::Int)
        }
        Runtime::IntClamp => {
            let value = int_arg(0)?;
            let first = int_arg(1)?;
            let second = int_arg(2)?;
            number::integer(function, [value, first, second]).map(Folded::Int)
        }
        Runtime::FloatAbs | Runtime::FloatFloor | Runtime::FloatCeil | Runtime::FloatRound => {
            let value = float_arg(0)?;
            number::float(function, [value, 0.0, 0.0]).map(Folded::Float)
        }
        Runtime::FloatMin | Runtime::FloatMax => {
            let value = float_arg(0)?;
            let first = float_arg(1)?;
            number::float(function, [value, first, 0.0]).map(Folded::Float)
        }
        Runtime::FloatClamp => {
            let value = float_arg(0)?;
            let first = float_arg(1)?;
            let second = float_arg(2)?;
            number::float(function, [value, first, second]).map(Folded::Float)
        }
        Runtime::Trim => Some(Folded::String(string_arg(0)?.trim().to_owned())),
        Runtime::TrimStart => Some(Folded::String(string_arg(0)?.trim_start().to_owned())),
        Runtime::TrimEnd => Some(Folded::String(string_arg(0)?.trim_end().to_owned())),
        Runtime::Lowercase => {
            let source = string_arg(0)?;
            text::convert_case(text::Case::Lower, source, MAX_LITERAL_BYTES).map(Folded::String)
        }
        Runtime::Uppercase => {
            let source = string_arg(0)?;
            text::convert_case(text::Case::Upper, source, MAX_LITERAL_BYTES).map(Folded::String)
        }
        Runtime::ByteLen => string_arg(0).map(|source| Folded::Int(source.len() as i64)),
        Runtime::StartsWith => {
            let source = string_arg(0)?;
            let pattern = string_arg(1)?;
            Some(Folded::Int(i64::from(source.starts_with(pattern))))
        }
        Runtime::EndsWith => {
            let source = string_arg(0)?;
            let pattern = string_arg(1)?;
            Some(Folded::Int(i64::from(source.ends_with(pattern))))
        }
        Runtime::FloatIsFinite => {
            let value = float_arg(0)?;
            Some(Folded::Int(i64::from(value.is_finite())))
        }
        Runtime::Contains => {
            let source = string_arg(0)?;
            let pattern = string_arg(1)?;
            Some(Folded::Int(i64::from(source.contains(pattern))))
        }
        Runtime::Replace => {
            let source = string_arg(0)?;
            let pattern = string_arg(1)?;
            let replacement = string_arg(2)?;
            if pattern.is_empty() {
                return None;
            }
            let count = source.matches(pattern).count();
            let removed = count.checked_mul(pattern.len())?;
            let added = count.checked_mul(replacement.len())?;
            let length = source.len().checked_sub(removed)?.checked_add(added)?;
            if length > MAX_LITERAL_BYTES {
                return None;
            }
            let result = source.replace(pattern, replacement);
            (result.len() <= MAX_LITERAL_BYTES).then_some(Folded::String(result))
        }
        Runtime::Hex | Runtime::Base64 | Runtime::Base64Url | Runtime::Url => {
            let input = bytes_arg(0)?;
            let mut output = Vec::new();
            let mut offset = 0;
            while offset < input.len() {
                let used = encoding::chunk(function, &input[offset..], |part| {
                    output.extend_from_slice(part)
                })?;
                if used == 0 || output.len() > MAX_LITERAL_BYTES {
                    return None;
                }
                offset += used;
            }
            String::from_utf8(output).ok().map(Folded::String)
        }
        Runtime::BytesContains | Runtime::BytesStarts | Runtime::BytesEnds => {
            let input = bytes_arg(0)?;
            let pattern = bytes_arg(1)?;
            let matched = if pattern.is_empty() {
                true
            } else if pattern.len() > input.len() {
                false
            } else {
                match function {
                    Runtime::BytesStarts => input.starts_with(pattern),
                    Runtime::BytesEnds => input.ends_with(pattern),
                    _ => input.windows(pattern.len()).any(|window| window == pattern),
                }
            };
            Some(Folded::Int(i64::from(matched)))
        }
        _ => None,
    }
}
