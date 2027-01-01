use super::*;

/// Typing rules for pure operations: constants, literals, scalar arithmetic
/// and conversions, record/list/bytes/string and map access. These never
/// inspect or mutate control-flow validation state, unlike the effect and
/// control-flow operations that stay in `function.rs`.
pub(super) fn pure_operation_valid(
    instruction: &Instruction,
    state: ValueType,
    types: &[ValueType],
    schemas: wings_abi::SchemaSet<'_>,
    allow_state: bool,
    seen_proc_gc_point: bool,
    parameters: &[(String, ValueType)],
) -> Option<bool> {
    let result_ty = instruction.ty;
    Some(match instruction.operation.clone() {
        Operation::Constant(value) => result_ty.accepts(value),
        Operation::StringLiteral(ref value) => {
            result_ty == ValueType::StringRef && value.len() <= 65536
        }
        Operation::FormatString {
            ref blob,
            ref pieces,
            ref arguments,
        } => {
            result_ty == ValueType::StringRef
                && !pieces.is_empty()
                && pieces.len() <= wings_abi::MAX_FORMAT_PIECES
                && arguments.len() <= pieces.len()
                && blob.len() <= 65536
                && pieces.iter().all(|piece| match *piece {
                    FormatPiece::Literal { offset, len } => (offset as usize)
                        .checked_add(len as usize)
                        .is_some_and(|end| {
                            end <= blob.len()
                                && blob.is_char_boundary(offset as usize)
                                && blob.is_char_boundary(end)
                        }),
                    FormatPiece::String(idx) => {
                        arguments.get(idx).and_then(|&r| types.get(r))
                            == Some(&ValueType::StringRef)
                    }
                    FormatPiece::Int(idx) => {
                        arguments.get(idx).and_then(|&r| types.get(r)) == Some(&ValueType::Int)
                    }
                    FormatPiece::Float(idx) => {
                        arguments.get(idx).and_then(|&r| types.get(r)) == Some(&ValueType::Float)
                    }
                    FormatPiece::Bool(idx) => {
                        arguments.get(idx).and_then(|&r| types.get(r)) == Some(&ValueType::Bool)
                    }
                })
        }
        Operation::PackBytes { widths, arguments } => {
            result_ty == ValueType::BytesRef
                && widths.len() == arguments.len()
                && !widths.is_empty()
                && widths.len() <= wings_abi::MAX_FORMAT_PIECES
                && widths
                    .iter()
                    .zip(arguments)
                    .all(|(&width, reg)| match width {
                        wings_abi::PACK_U8
                        | wings_abi::PACK_U16_BE
                        | wings_abi::PACK_U16_LE
                        | wings_abi::PACK_U32_BE
                        | wings_abi::PACK_U32_LE
                        | wings_abi::PACK_I64_BE => types.get(reg) == Some(&ValueType::Int),
                        wings_abi::PACK_BYTES => types.get(reg) == Some(&ValueType::BytesRef),
                        _ => false,
                    })
        }
        Operation::JsonExtend(arguments) => {
            result_ty == ValueType::JsonRef
                && (3..=wings_abi::MAX_FORMAT_PIECES).contains(&arguments.len())
                && arguments
                    .iter()
                    .all(|&reg| types.get(reg) == Some(&ValueType::JsonRef))
        }
        Operation::PackObject(arguments) => {
            result_ty == ValueType::JsonRef
                && arguments.len() % 2 == 0
                && arguments.len() <= 2 * wings_abi::MAX_FORMAT_PIECES
                && arguments.as_chunks::<2>().0.iter().all(|pair| {
                    types.get(pair[0]) == Some(&ValueType::StringRef)
                        && types.get(pair[1]) == Some(&ValueType::JsonRef)
                })
        }
        Operation::BytesLiteral(ref value) => {
            result_ty == ValueType::BytesRef && value.len() <= 65536
        }
        Operation::IntToString(value) => {
            result_ty == ValueType::StringRef && types.get(value) == Some(&ValueType::Int)
        }
        Operation::FloatToString(value) => {
            result_ty == ValueType::StringRef && types.get(value) == Some(&ValueType::Float)
        }
        Operation::IntToFloat(value) => {
            result_ty == ValueType::Float && types.get(value) == Some(&ValueType::Int)
        }
        Operation::FloatToInt(value) => {
            result_ty == ValueType::Int && types.get(value) == Some(&ValueType::Float)
        }
        Operation::BoolToString(value) => {
            result_ty == ValueType::StringRef && types.get(value) == Some(&ValueType::Bool)
        }
        Operation::RecordNew { .. } | Operation::RecordField { .. } => true,
        Operation::State => allow_state && result_ty == state,
        Operation::Argument(index) => {
            (!result_ty.is_reference() || allow_state || !seen_proc_gc_point)
                && parameters
                    .get(index)
                    .is_some_and(|parameter| parameter.1 == result_ty)
        }
        Operation::Negate(value) => {
            matches!(result_ty, ValueType::Int | ValueType::Float)
                && types.get(value) == Some(&result_ty)
        }
        Operation::Binary(operator, left, right) => {
            let float_valid = result_ty == ValueType::Float
                && matches!(
                    operator,
                    Operator::Add | Operator::Subtract | Operator::Multiply | Operator::Divide
                );
            (result_ty == ValueType::Int || float_valid)
                && types.get(left) == Some(&result_ty)
                && types.get(right) == Some(&result_ty)
        }
        Operation::Compare(comparison, left, right) => {
            result_ty == ValueType::Bool
                && types.get(left) == types.get(right)
                && match comparison {
                    Comparison::Equal | Comparison::NotEqual => matches!(
                        types.get(left),
                        Some(
                            ValueType::Int
                                | ValueType::Float
                                | ValueType::Bool
                                | ValueType::Unit
                                | ValueType::Pid
                                | ValueType::RequestId
                        )
                    ),
                    _ => matches!(types.get(left), Some(ValueType::Int | ValueType::Float)),
                }
        }
        Operation::Collect => result_ty == ValueType::Unit,
        Operation::Fail(message) => {
            message.is_none_or(|reg| types.get(reg) == Some(&ValueType::StringRef))
        }
        Operation::EmptyInts => {
            matches!(result_ty, ValueType::ListRef(idx) if schemas.list_element(idx).is_some())
        }
        Operation::ListCursor(part, list, index) => {
            use crate::ScalarListCursor;
            let Some(&list_ty) = types.get(list) else {
                return Some(false);
            };
            let ValueType::ListRef(idx) = list_ty else {
                return Some(false);
            };
            let Some(elem) = schemas.list_element(idx) else {
                return Some(false);
            };
            !elem.is_reference()
                && types.get(index) == Some(&ValueType::Int)
                && match part {
                    ScalarListCursor::HasNext => result_ty == ValueType::Bool,
                    ScalarListCursor::Item => result_ty == elem,
                    ScalarListCursor::NextList => result_ty == list_ty,
                    ScalarListCursor::NextIndex => result_ty == ValueType::Int,
                }
        }
        Operation::PrependInt(value, tail) => {
            matches!(
                result_ty,
                ValueType::ListRef(idx)
                    if schemas
                        .list_element(idx)
                        .is_some_and(|elem| !elem.is_reference() && types.get(value) == Some(&elem))
            ) && types.get(tail) == Some(&result_ty)
        }
        Operation::HeadInt(value) => matches!(
            types.get(value),
            Some(&ValueType::ListRef(idx))
                if schemas
                    .list_element(idx)
                    .is_some_and(|elem| !elem.is_reference() && result_ty == elem)
        ),
        Operation::PrependRef(value, tail) => {
            matches!(
                result_ty,
                ValueType::ListRef(idx)
                    if schemas
                        .list_element(idx)
                        .is_some_and(|elem| elem.is_reference() && types.get(value) == Some(&elem))
            ) && types.get(tail) == Some(&result_ty)
        }
        Operation::HeadRef(value) => matches!(
            types.get(value),
            Some(&ValueType::ListRef(idx))
                if schemas
                    .list_element(idx)
                    .is_some_and(|elem| elem.is_reference() && result_ty == elem)
        ),
        Operation::TailInts(value) => matches!(
            types.get(value),
            Some(&ValueType::ListRef(idx))
                if schemas.is_scalar_list(ValueType::ListRef(idx))
                    && result_ty == ValueType::ListRef(idx)
        ),
        Operation::TailRefs(value) => matches!(
            types.get(value),
            Some(&ValueType::ListRef(idx))
                if schemas
                    .list_element(idx)
                    .is_some_and(ValueType::is_reference)
                    && result_ty == ValueType::ListRef(idx)
        ),
        Operation::IsEmptyInts(value) => {
            result_ty == ValueType::Bool && types.get(value).is_some_and(|ty| ty.is_list())
        }
        Operation::FillBytes(length, value) => {
            result_ty == ValueType::BytesRef
                && types.get(length) == Some(&ValueType::Int)
                && types.get(value) == Some(&ValueType::Int)
        }
        Operation::BytesLen(value) => {
            result_ty == ValueType::Int && types.get(value) == Some(&ValueType::BytesRef)
        }
        Operation::StringFromBytes(value) => {
            result_ty == ValueType::StringRef && types.get(value) == Some(&ValueType::BytesRef)
        }
        Operation::StringBytes(value) => {
            result_ty == ValueType::BytesRef && types.get(value) == Some(&ValueType::StringRef)
        }
        Operation::Stdlib {
            function,
            arguments,
        } => wings_stdlib::BUILTINS.iter().any(|entry| {
            entry.lowering == wings_stdlib::Lowering::Runtime(function)
                && arguments.len() == entry.parameters.len() + usize::from(!entry.is_static)
                && (!entry.is_static)
                    .then_some(entry.receiver)
                    .into_iter()
                    .chain(entry.parameters.iter().copied())
                    .zip(&arguments)
                    .all(|(kind, register)| {
                        types
                            .get(*register)
                            .is_some_and(|ty| builtin_type(kind, *ty))
                    })
                && builtin_type(entry.result, result_ty)
        }),
        Operation::StringLen(value) => {
            result_ty == ValueType::Int && types.get(value) == Some(&ValueType::StringRef)
        }
        Operation::StringAt(value, index) => {
            result_ty == ValueType::Int
                && types.get(value) == Some(&ValueType::StringRef)
                && types.get(index) == Some(&ValueType::Int)
        }
        Operation::StringSlice([value, start, length]) => {
            result_ty == ValueType::StringRef
                && types.get(value) == Some(&ValueType::StringRef)
                && types.get(start) == Some(&ValueType::Int)
                && types.get(length) == Some(&ValueType::Int)
        }
        Operation::ConcatStrings(left, right) => {
            result_ty == ValueType::StringRef
                && types.get(left) == Some(&ValueType::StringRef)
                && types.get(right) == Some(&ValueType::StringRef)
        }
        Operation::EqualStrings(left, right) => {
            // Byte equality of string-layout heap values; json documents ride
            // the same layout, so canonical json equality shares this op.
            result_ty == ValueType::Bool
                && types.get(left) == types.get(right)
                && matches!(
                    types.get(left),
                    Some(ValueType::StringRef | ValueType::JsonRef)
                )
        }
        Operation::ByteAt(value, index) | Operation::ReadI64Be(value, index) => {
            result_ty == ValueType::Int
                && types.get(value) == Some(&ValueType::BytesRef)
                && types.get(index) == Some(&ValueType::Int)
        }
        Operation::ReplaceByte([value, index, byte])
        | Operation::ReplaceI64Be([value, index, byte]) => {
            result_ty == ValueType::BytesRef
                && types.get(value) == Some(&ValueType::BytesRef)
                && types.get(index) == Some(&ValueType::Int)
                && types.get(byte) == Some(&ValueType::Int)
        }
        Operation::BytesSlice([value, start, length]) => {
            result_ty == ValueType::BytesRef
                && types.get(value) == Some(&ValueType::BytesRef)
                && types.get(start) == Some(&ValueType::Int)
                && types.get(length) == Some(&ValueType::Int)
        }
        Operation::ConcatBytes(left, right) => {
            result_ty == ValueType::BytesRef
                && types.get(left) == Some(&ValueType::BytesRef)
                && types.get(right) == Some(&ValueType::BytesRef)
        }
        Operation::MapEmpty(flags) => result_ty.is_map() && flags <= 3,
        Operation::MapLen(map) => {
            result_ty == ValueType::Int && types.get(map).is_some_and(|ty| ty.is_map())
        }
        Operation::MapContains(map, key) => {
            result_ty == ValueType::Bool
                && types.get(map).is_some_and(|ty| ty.is_map())
                && matches!(
                    types.get(key),
                    Some(ValueType::Int | ValueType::StringRef | ValueType::Pid)
                )
        }
        Operation::MapGet(map, key) => {
            types.get(map).is_some_and(|ty| ty.is_map())
                && matches!(
                    types.get(key),
                    Some(ValueType::Int | ValueType::StringRef | ValueType::Pid)
                )
        }
        Operation::MapSet([map, key, val]) => {
            result_ty.is_map()
                && types.get(map) == Some(&result_ty)
                && matches!(
                    types.get(key),
                    Some(ValueType::Int | ValueType::StringRef | ValueType::Pid)
                )
                && types.get(val).is_some()
        }
        Operation::MapRemove(map, key) => {
            result_ty.is_map()
                && types.get(map) == Some(&result_ty)
                && matches!(
                    types.get(key),
                    Some(ValueType::Int | ValueType::StringRef | ValueType::Pid)
                )
        }
        Operation::MapKeyAt(map, index) => {
            matches!(
                result_ty,
                ValueType::Int | ValueType::StringRef | ValueType::Pid
            ) && types.get(map).is_some_and(|ty| ty.is_map())
                && types.get(index) == Some(&ValueType::Int)
        }
        Operation::MapValAt(map, index) => {
            types.get(map).is_some_and(|ty| ty.is_map())
                && types.get(index) == Some(&ValueType::Int)
        }
        Operation::JsonParse { schema, text } => {
            result_ty == ValueType::RecordRef(schema)
                && types.get(text) == Some(&ValueType::StringRef)
        }
        Operation::JsonNull => result_ty == ValueType::JsonRef,
        Operation::JsonBool(value) => {
            result_ty == ValueType::JsonRef && types.get(value) == Some(&ValueType::Bool)
        }
        Operation::JsonInt(value) => {
            result_ty == ValueType::JsonRef && types.get(value) == Some(&ValueType::Int)
        }
        Operation::JsonFloat(value) => {
            result_ty == ValueType::JsonRef && types.get(value) == Some(&ValueType::Float)
        }
        Operation::JsonStr(value) => {
            result_ty == ValueType::JsonRef && types.get(value) == Some(&ValueType::StringRef)
        }
        Operation::JsonArray(items) => {
            result_ty == ValueType::JsonRef && types.get(items).is_some_and(|ty| ty.is_list())
        }
        Operation::JsonObject => result_ty == ValueType::JsonRef,
        Operation::JsonRender(value) => {
            result_ty == ValueType::StringRef && types.get(value) == Some(&ValueType::JsonRef)
        }
        Operation::JsonGet { schema, value, key } => {
            result_ty == ValueType::RecordRef(schema)
                && types.get(value) == Some(&ValueType::JsonRef)
                && types.get(key) == Some(&ValueType::StringRef)
        }
        Operation::JsonAt {
            schema,
            value,
            index,
        } => {
            result_ty == ValueType::RecordRef(schema)
                && types.get(value) == Some(&ValueType::JsonRef)
                && types.get(index) == Some(&ValueType::Int)
        }
        Operation::JsonAsStr { schema, value }
        | Operation::JsonAsInt { schema, value }
        | Operation::JsonAsFloat { schema, value }
        | Operation::JsonAsBool { schema, value } => {
            result_ty == ValueType::RecordRef(schema)
                && types.get(value) == Some(&ValueType::JsonRef)
        }
        Operation::JsonLen(value) | Operation::JsonKind(value) => {
            result_ty == ValueType::Int && types.get(value) == Some(&ValueType::JsonRef)
        }
        Operation::JsonSet([value, key, item]) => {
            result_ty == ValueType::JsonRef
                && types.get(value) == Some(&ValueType::JsonRef)
                && types.get(key) == Some(&ValueType::StringRef)
                && types.get(item) == Some(&ValueType::JsonRef)
        }
        Operation::JsonItem(value, index) => {
            result_ty == ValueType::JsonRef
                && types.get(value) == Some(&ValueType::JsonRef)
                && types.get(index) == Some(&ValueType::Int)
        }
        Operation::JsonPush(value, item) => {
            result_ty == ValueType::JsonRef
                && types.get(value) == Some(&ValueType::JsonRef)
                && types.get(item) == Some(&ValueType::JsonRef)
        }
        Operation::JsonKeys(value) => {
            result_ty.is_list() && types.get(value) == Some(&ValueType::JsonRef)
        }
        _ => return None,
    })
}

pub(super) fn validate_builtin_layout(
    program: &Program,
    function: &Function,
    instruction: &Instruction,
) -> Result<(), String> {
    match &instruction.operation {
        Operation::Stdlib {
            function:
                operation @ (wings_stdlib::Runtime::ParseInt
                | wings_stdlib::Runtime::ParseRadix
                | wings_stdlib::Runtime::IntCheckedAdd
                | wings_stdlib::Runtime::IntCheckedMul
                | wings_stdlib::Runtime::StripPrefix
                | wings_stdlib::Runtime::StripSuffix
                | wings_stdlib::Runtime::ParseFloat
                | wings_stdlib::Runtime::FloatSqrt
                | wings_stdlib::Runtime::FromHex
                | wings_stdlib::Runtime::FromBase64
                | wings_stdlib::Runtime::FromBase64Url
                | wings_stdlib::Runtime::FromUrl
                | wings_stdlib::Runtime::IndexOf
                | wings_stdlib::Runtime::BytesIndexOf
                | wings_stdlib::Runtime::BytesTryToStr),
            ..
        } => {
            let expected = match operation {
                wings_stdlib::Runtime::ParseInt
                | wings_stdlib::Runtime::ParseRadix
                | wings_stdlib::Runtime::IntCheckedAdd
                | wings_stdlib::Runtime::IntCheckedMul
                | wings_stdlib::Runtime::IndexOf
                | wings_stdlib::Runtime::BytesIndexOf => ValueType::Int,
                wings_stdlib::Runtime::ParseFloat | wings_stdlib::Runtime::FloatSqrt => {
                    ValueType::Float
                }
                wings_stdlib::Runtime::BytesTryToStr
                | wings_stdlib::Runtime::StripPrefix
                | wings_stdlib::Runtime::StripSuffix => ValueType::StringRef,
                _ => ValueType::BytesRef,
            };
            let ValueType::RecordRef(schema) = instruction.ty else {
                return Err("expected nullable standard library result".into());
            };
            let fields = &program.schemas.records[usize::from(schema)].fields;
            if !matches!(fields.as_slice(), [(_, ValueType::Bool), (_, inner)] if *inner == expected)
            {
                return Err("invalid nullable standard library layout".into());
            }
        }
        Operation::Stdlib {
            function: wings_stdlib::Runtime::Split,
            ..
        }
        | Operation::JsonKeys(_)
            if !matches!(instruction.ty, ValueType::ListRef(index) if program.schema_set().list_element(index) == Some(ValueType::StringRef)) =>
        {
            return Err("expected a list of strings".into());
        }
        Operation::Stdlib {
            function: wings_stdlib::Runtime::Join,
            arguments,
        } => {
            let Some(&list_reg) = arguments.first() else {
                return Err("join requires a list of strings".into());
            };
            let is_str_list = function
                .instructions
                .get(list_reg)
                .map(|inst| inst.ty)
                .is_some_and(|ty| {
                    matches!(ty, ValueType::ListRef(index) if program.schema_set().list_element(index) == Some(ValueType::StringRef))
                });
            if !is_str_list {
                return Err("join requires a list of strings".into());
            }
        }
        _ => {}
    }
    Ok(())
}

fn builtin_type(kind: wings_stdlib::Kind, ty: ValueType) -> bool {
    use wings_stdlib::Kind;
    matches!(
        (kind, ty),
        (Kind::Str, ValueType::StringRef)
            | (Kind::Bytes, ValueType::BytesRef)
            | (Kind::Int, ValueType::Int)
            | (Kind::Float, ValueType::Float)
            | (Kind::Optional(_), ValueType::RecordRef(_))
            | (Kind::Bool, ValueType::Bool)
            | (Kind::Items(&Kind::Str), ValueType::ListRef(_))
    )
}
