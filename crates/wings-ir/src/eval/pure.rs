//! Pure (non-control-flow, non-effect) IR operation evaluation.

use wings_abi::ValueType;

use super::json::{JsonValue, parse_canonical};
use super::stdlib::{eval_stdlib, make_opt};
use super::value::{eval_binary, eval_compare};
use super::{EvalFault, MapKey, Value};
use crate::{FormatPiece, Instruction, Operation, Program, ScalarListCursor};

const MAX_BYTES: usize = 4 << 20;

fn float_to_str(value: f64) -> String {
    let mut buf = [0u8; 40];
    let bytes = wings_stdlib::number::format_f64(value, &mut buf);
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .unwrap_or_else(|_| value.to_string())
}

pub(super) fn eval_pure(
    program: &Program,
    instruction: &Instruction,
    regs: &[Option<Value>],
    state: Option<&Value>,
    args: &[Value],
) -> Result<Value, EvalFault> {
    let get = |reg: usize| -> Result<&Value, EvalFault> {
        regs.get(reg)
            .and_then(|v| v.as_ref())
            .ok_or(EvalFault::InvalidIr("uninitialized register operand"))
    };

    match &instruction.operation {
        Operation::Constant(raw) => Ok(match instruction.ty {
            ValueType::Int => Value::Int(*raw),
            ValueType::Float => Value::Float(f64::from_bits(*raw as u64)),
            ValueType::Bool => Value::Bool(*raw != 0),
            ValueType::Unit => Value::Unit,
            _ => return Err(EvalFault::InvalidIr("unexpected constant type")),
        }),
        Operation::NullPid => Ok(Value::Pid(0)),
        Operation::NullRequestId => Ok(Value::RequestId(0)),
        Operation::IntToRequestId(r) => Ok(Value::RequestId(get(*r)?.as_int()?)),
        Operation::State => state
            .cloned()
            .ok_or(EvalFault::InvalidIr("state read outside actor handler")),
        Operation::Argument(idx) => args
            .get(*idx)
            .cloned()
            .ok_or(EvalFault::InvalidIr("argument index out of bounds")),
        Operation::Collect => Ok(Value::Unit),
        Operation::Negate(r) => match get(*r)? {
            Value::Int(v) => v.checked_neg().map(Value::Int).ok_or(EvalFault::Overflow),
            Value::Float(v) => Ok(Value::Float(-*v)),
            _ => Err(EvalFault::InvalidIr("negate requires int or float")),
        },
        Operation::IntToFloat(r) => Ok(Value::Float(get(*r)?.as_int()? as f64)),
        Operation::FloatToInt(r) => {
            let v = get(*r)?.as_float()?;
            if (-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&v) {
                Ok(Value::Int(v as i64))
            } else {
                Err(EvalFault::Overflow)
            }
        }
        Operation::IntToString(r) => Ok(Value::Str(get(*r)?.as_int()?.to_string())),
        Operation::FloatToString(r) => Ok(Value::Str(float_to_str(get(*r)?.as_float()?))),
        Operation::BoolToString(r) => Ok(Value::Str(if get(*r)?.as_bool()? {
            "true".into()
        } else {
            "false".into()
        })),
        Operation::Binary(op, l, r) => eval_binary(*op, get(*l)?, get(*r)?),
        Operation::Compare(cmp, l, r) => eval_compare(*cmp, get(*l)?, get(*r)?),
        Operation::StringLiteral(s) => Ok(Value::Str(s.clone())),
        Operation::BytesLiteral(b) => Ok(Value::Bytes(b.clone())),
        Operation::FormatString {
            blob,
            pieces,
            arguments,
        } => {
            let mut out = String::new();
            for piece in pieces {
                match *piece {
                    FormatPiece::Literal { offset, len } => {
                        let start = offset as usize;
                        let end = start + len as usize;
                        out.push_str(
                            blob.get(start..end)
                                .ok_or(EvalFault::InvalidIr("invalid format piece slice"))?,
                        );
                    }
                    FormatPiece::String(idx) => out.push_str(get(arguments[idx])?.as_str()?),
                    FormatPiece::Int(idx) => {
                        out.push_str(&get(arguments[idx])?.as_int()?.to_string())
                    }
                    FormatPiece::Float(idx) => {
                        out.push_str(&float_to_str(get(arguments[idx])?.as_float()?))
                    }
                    FormatPiece::Bool(idx) => out.push_str(if get(arguments[idx])?.as_bool()? {
                        "true"
                    } else {
                        "false"
                    }),
                }
            }
            if out.len() > MAX_BYTES {
                return Err(EvalFault::InvalidString);
            }
            Ok(Value::Str(out))
        }
        Operation::PackBytes { widths, arguments } => {
            let mut out = Vec::new();
            for (&width, &reg) in widths.iter().zip(arguments) {
                match width {
                    wings_abi::PACK_U8 => {
                        let v = get(reg)?.as_int()?;
                        let b = u8::try_from(v).map_err(|_| EvalFault::InvalidBytes)?;
                        out.push(b);
                    }
                    wings_abi::PACK_U16_BE => {
                        let v = u16::try_from(get(reg)?.as_int()?)
                            .map_err(|_| EvalFault::InvalidBytes)?;
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    wings_abi::PACK_U16_LE => {
                        let v = u16::try_from(get(reg)?.as_int()?)
                            .map_err(|_| EvalFault::InvalidBytes)?;
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    wings_abi::PACK_U32_BE => {
                        let v = u32::try_from(get(reg)?.as_int()?)
                            .map_err(|_| EvalFault::InvalidBytes)?;
                        out.extend_from_slice(&v.to_be_bytes());
                    }
                    wings_abi::PACK_U32_LE => {
                        let v = u32::try_from(get(reg)?.as_int()?)
                            .map_err(|_| EvalFault::InvalidBytes)?;
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                    wings_abi::PACK_I64_BE => {
                        out.extend_from_slice(&get(reg)?.as_int()?.to_be_bytes());
                    }
                    wings_abi::PACK_BYTES => {
                        out.extend_from_slice(get(reg)?.as_bytes()?);
                    }
                    _ => return Err(EvalFault::InvalidBytes),
                }
                if out.len() > MAX_BYTES {
                    return Err(EvalFault::InvalidBytes);
                }
            }
            Ok(Value::Bytes(out))
        }
        Operation::RecordNew { schema, arguments } => {
            let mut fields = Vec::with_capacity(arguments.len());
            for &reg in arguments {
                fields.push(get(reg)?.clone());
            }
            Ok(Value::Record {
                schema: *schema,
                fields,
            })
        }
        Operation::RecordField { value, field } => {
            let fields = get(*value)?.as_record_fields()?;
            fields
                .get(*field)
                .cloned()
                .ok_or(EvalFault::InvalidIr("record field out of bounds"))
        }
        Operation::EmptyInts => Ok(Value::List(Vec::new())),
        Operation::PrependInt(h, t) | Operation::PrependRef(h, t) => {
            let mut next = Vec::with_capacity(get(*t)?.as_list()?.len() + 1);
            next.push(get(*h)?.clone());
            next.extend_from_slice(get(*t)?.as_list()?);
            Ok(Value::List(next))
        }
        Operation::HeadInt(l) | Operation::HeadRef(l) => get(*l)?
            .as_list()?
            .first()
            .cloned()
            .ok_or(EvalFault::EmptyList),
        Operation::TailInts(l) | Operation::TailRefs(l) => {
            let list = get(*l)?.as_list()?;
            if list.is_empty() {
                return Err(EvalFault::EmptyList);
            }
            Ok(Value::List(list[1..].to_vec()))
        }
        Operation::IsEmptyInts(l) => Ok(Value::Bool(get(*l)?.as_list()?.is_empty())),
        Operation::ListCursor(part, l, idx) => {
            let list = get(*l)?.as_list()?;
            let index = get(*idx)?.as_int()?;
            match part {
                ScalarListCursor::HasNext => Ok(Value::Bool(!list.is_empty())),
                ScalarListCursor::Item => list.first().cloned().ok_or(EvalFault::EmptyList),
                ScalarListCursor::NextList => {
                    if list.is_empty() {
                        return Err(EvalFault::EmptyList);
                    }
                    Ok(Value::List(list[1..].to_vec()))
                }
                ScalarListCursor::NextIndex => Ok(Value::Int(index)),
            }
        }
        Operation::FillBytes(len, byte) => {
            let len = usize::try_from(get(*len)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            let byte = u8::try_from(get(*byte)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            if len > MAX_BYTES {
                return Err(EvalFault::InvalidBytes);
            }
            Ok(Value::Bytes(vec![byte; len]))
        }
        Operation::BytesLen(b) => Ok(Value::Int(get(*b)?.as_bytes()?.len() as i64)),
        Operation::ByteAt(b, idx) => {
            let bytes = get(*b)?.as_bytes()?;
            let idx = usize::try_from(get(*idx)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            bytes
                .get(idx)
                .map(|&v| Value::Int(i64::from(v)))
                .ok_or(EvalFault::InvalidBytes)
        }
        Operation::ReplaceByte([b, idx, val]) => {
            let mut next = get(*b)?.as_bytes()?.to_vec();
            let idx = usize::try_from(get(*idx)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            let byte = u8::try_from(get(*val)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            let slot = next.get_mut(idx).ok_or(EvalFault::InvalidBytes)?;
            *slot = byte;
            Ok(Value::Bytes(next))
        }
        Operation::ReadI64Be(b, idx) => {
            let bytes = get(*b)?.as_bytes()?;
            let idx = usize::try_from(get(*idx)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            let slice = bytes
                .get(idx..idx.checked_add(8).ok_or(EvalFault::InvalidBytes)?)
                .ok_or(EvalFault::InvalidBytes)?;
            Ok(Value::Int(i64::from_be_bytes(
                slice.try_into().map_err(|_| EvalFault::InvalidBytes)?,
            )))
        }
        Operation::ReplaceI64Be([b, idx, val]) => {
            let mut next = get(*b)?.as_bytes()?.to_vec();
            let idx = usize::try_from(get(*idx)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            let end = idx.checked_add(8).ok_or(EvalFault::InvalidBytes)?;
            let slice = next.get_mut(idx..end).ok_or(EvalFault::InvalidBytes)?;
            slice.copy_from_slice(&get(*val)?.as_int()?.to_be_bytes());
            Ok(Value::Bytes(next))
        }
        Operation::BytesSlice([b, start, len]) => {
            let bytes = get(*b)?.as_bytes()?;
            let start =
                usize::try_from(get(*start)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            let len = usize::try_from(get(*len)?.as_int()?).map_err(|_| EvalFault::InvalidBytes)?;
            let end = start.checked_add(len).ok_or(EvalFault::InvalidBytes)?;
            let slice = bytes.get(start..end).ok_or(EvalFault::InvalidBytes)?;
            Ok(Value::Bytes(slice.to_vec()))
        }
        Operation::ConcatBytes(l, r) => {
            let left = get(*l)?.as_bytes()?;
            let right = get(*r)?.as_bytes()?;
            if left.len().saturating_add(right.len()) > MAX_BYTES {
                return Err(EvalFault::InvalidBytes);
            }
            let mut out = Vec::with_capacity(left.len() + right.len());
            out.extend_from_slice(left);
            out.extend_from_slice(right);
            Ok(Value::Bytes(out))
        }
        Operation::StringFromBytes(b) => {
            let text = std::str::from_utf8(get(*b)?.as_bytes()?)
                .map_err(|_| EvalFault::InvalidString)?
                .to_owned();
            Ok(Value::Str(text))
        }
        Operation::StringBytes(s) => Ok(Value::Bytes(get(*s)?.as_str()?.as_bytes().to_vec())),
        Operation::StringLen(s) => Ok(Value::Int(get(*s)?.as_str()?.chars().count() as i64)),
        Operation::StringAt(s, idx) => {
            let idx =
                usize::try_from(get(*idx)?.as_int()?).map_err(|_| EvalFault::InvalidStringIndex)?;
            get(*s)?
                .as_str()?
                .chars()
                .nth(idx)
                .map(|c| Value::Int(i64::from(c as u32)))
                .ok_or(EvalFault::InvalidStringIndex)
        }
        Operation::StringSlice([s, start, len]) => {
            let text = get(*s)?.as_str()?;
            let start = usize::try_from(get(*start)?.as_int()?)
                .map_err(|_| EvalFault::InvalidStringIndex)?;
            let len =
                usize::try_from(get(*len)?.as_int()?).map_err(|_| EvalFault::InvalidStringIndex)?;
            let end = start
                .checked_add(len)
                .ok_or(EvalFault::InvalidStringIndex)?;
            let total = text.chars().count();
            if end > total {
                return Err(EvalFault::InvalidStringIndex);
            }
            let sliced: String = text.chars().skip(start).take(len).collect();
            Ok(Value::Str(sliced))
        }
        Operation::ConcatStrings(l, r) => {
            let left = get(*l)?.as_str()?;
            let right = get(*r)?.as_str()?;
            if left.len().saturating_add(right.len()) > MAX_BYTES {
                return Err(EvalFault::InvalidString);
            }
            let mut out = String::with_capacity(left.len() + right.len());
            out.push_str(left);
            out.push_str(right);
            Ok(Value::Str(out))
        }
        Operation::EqualStrings(l, r) => match (get(*l)?, get(*r)?) {
            (Value::Str(a), Value::Str(b)) => Ok(Value::Bool(a == b)),
            (Value::Json(a), Value::Json(b)) => Ok(Value::Bool(a.render() == b.render())),
            _ => Err(EvalFault::InvalidIr("equal strings requires str or json")),
        },
        Operation::MapEmpty(flags) => Ok(Value::Map {
            flags: *flags,
            entries: Vec::new(),
        }),
        Operation::MapLen(m) => Ok(Value::Int(get(*m)?.as_map()?.1.len() as i64)),
        Operation::MapContains(m, k) => {
            let (_, entries) = get(*m)?.as_map()?;
            let key = MapKey::from_value(get(*k)?)?;
            Ok(Value::Bool(entries.iter().any(|(ek, _)| ek == &key)))
        }
        Operation::MapGet(m, k) => {
            let (_, entries) = get(*m)?.as_map()?;
            let key = MapKey::from_value(get(*k)?)?;
            entries
                .iter()
                .find(|(ek, _)| ek == &key)
                .map(|(_, v)| v.clone())
                .ok_or(EvalFault::MapMissingKey)
        }
        Operation::MapSet([m, k, v]) => {
            let (flags, entries) = get(*m)?.as_map()?;
            let key = MapKey::from_value(get(*k)?)?;
            let val = get(*v)?.clone();
            let mut next = entries.to_vec();
            if let Some((_, slot)) = next.iter_mut().find(|(ek, _)| ek == &key) {
                *slot = val;
            } else {
                next.push((key, val));
            }
            Ok(Value::Map {
                flags,
                entries: next,
            })
        }
        Operation::MapRemove(m, k) => {
            let (flags, entries) = get(*m)?.as_map()?;
            let key = MapKey::from_value(get(*k)?)?;
            let next = entries
                .iter()
                .filter(|(ek, _)| ek != &key)
                .cloned()
                .collect();
            Ok(Value::Map {
                flags,
                entries: next,
            })
        }
        Operation::MapKeyAt(m, idx) => {
            let (_, entries) = get(*m)?.as_map()?;
            let idx =
                usize::try_from(get(*idx)?.as_int()?).map_err(|_| EvalFault::MapMissingKey)?;
            entries
                .get(idx)
                .map(|(k, _)| k.to_value())
                .ok_or(EvalFault::MapMissingKey)
        }
        Operation::MapValAt(m, idx) => {
            let (_, entries) = get(*m)?.as_map()?;
            let idx =
                usize::try_from(get(*idx)?.as_int()?).map_err(|_| EvalFault::MapMissingKey)?;
            entries
                .get(idx)
                .map(|(_, v)| v.clone())
                .ok_or(EvalFault::MapMissingKey)
        }
        Operation::Stdlib {
            function,
            arguments,
        } => {
            let mut eval_args = Vec::with_capacity(arguments.len());
            for &reg in arguments {
                eval_args.push(get(reg)?.clone());
            }
            eval_stdlib(program, *function, &eval_args, instruction.ty)
        }
        Operation::JsonParse { text, .. } => {
            let parsed = parse_canonical(get(*text)?.as_str()?).map(Value::Json);
            make_opt(program, instruction.ty, parsed)
        }
        Operation::JsonNull => Ok(Value::Json(JsonValue::Null)),
        Operation::JsonBool(v) => Ok(Value::Json(JsonValue::Bool(get(*v)?.as_bool()?))),
        Operation::JsonInt(v) => Ok(Value::Json(JsonValue::Int(get(*v)?.as_int()?))),
        Operation::JsonFloat(v) => {
            let f = get(*v)?.as_float()?;
            if !f.is_finite() {
                return Err(EvalFault::Overflow);
            }
            Ok(Value::Json(JsonValue::Float(f)))
        }
        Operation::JsonStr(v) => Ok(Value::Json(JsonValue::Str(get(*v)?.as_str()?.to_owned()))),
        Operation::JsonArray(v) => {
            let items: Result<Vec<JsonValue>, _> = get(*v)?
                .as_list()?
                .iter()
                .map(|item| item.as_json().cloned())
                .collect();
            Ok(Value::Json(JsonValue::Arr(items?)))
        }
        Operation::JsonObject => Ok(Value::Json(JsonValue::Obj(Vec::new()))),
        Operation::PackObject(arguments) => {
            let mut entries: Vec<(String, JsonValue)> = Vec::new();
            for pair in arguments.as_chunks::<2>().0 {
                let key = get(pair[0])?.as_str()?.to_owned();
                let val = get(pair[1])?.as_json()?.clone();
                if let Some((_, slot)) = entries.iter_mut().find(|(k, _)| k == &key) {
                    *slot = val;
                } else {
                    entries.push((key, val));
                }
            }
            Ok(Value::Json(JsonValue::Obj(entries)))
        }
        Operation::JsonExtend(arguments) => {
            let (&base, rest) = arguments
                .split_first()
                .ok_or(EvalFault::InvalidIr("json extend requires base array"))?;
            let mut items = Vec::with_capacity(rest.len());
            for &reg in rest {
                items.push(get(reg)?.as_json()?.clone());
            }
            Ok(Value::Json(get(base)?.as_json()?.extend(items)?))
        }
        Operation::JsonRender(v) => Ok(Value::Str(get(*v)?.as_json()?.render())),
        Operation::JsonGet { value, key, .. } => {
            let found = get(*value)?
                .as_json()?
                .get(get(*key)?.as_str()?)
                .cloned()
                .map(Value::Json);
            make_opt(program, instruction.ty, found)
        }
        Operation::JsonAt { value, index, .. } => {
            let found = get(*value)?
                .as_json()?
                .at(get(*index)?.as_int()?)
                .cloned()
                .map(Value::Json);
            make_opt(program, instruction.ty, found)
        }
        Operation::JsonItem(value, index) => get(*value)?
            .as_json()?
            .at(get(*index)?.as_int()?)
            .cloned()
            .map(Value::Json)
            .ok_or(EvalFault::InvalidJson),
        Operation::JsonAsStr { value, .. } => {
            let found = match get(*value)?.as_json()? {
                JsonValue::Str(s) => Some(Value::Str(s.clone())),
                _ => None,
            };
            make_opt(program, instruction.ty, found)
        }
        Operation::JsonAsInt { value, .. } => {
            let found = match get(*value)?.as_json()? {
                JsonValue::Int(n) => Some(Value::Int(*n)),
                _ => None,
            };
            make_opt(program, instruction.ty, found)
        }
        Operation::JsonAsFloat { value, .. } => {
            let found = match get(*value)?.as_json()? {
                JsonValue::Float(f) => Some(Value::Float(*f)),
                JsonValue::Int(n) => Some(Value::Float(*n as f64)),
                _ => None,
            };
            make_opt(program, instruction.ty, found)
        }
        Operation::JsonAsBool { value, .. } => {
            let found = match get(*value)?.as_json()? {
                JsonValue::Bool(b) => Some(Value::Bool(*b)),
                _ => None,
            };
            make_opt(program, instruction.ty, found)
        }
        Operation::JsonLen(v) => Ok(Value::Int(get(*v)?.as_json()?.len())),
        Operation::JsonKind(v) => Ok(Value::Int(get(*v)?.as_json()?.kind_code())),
        Operation::JsonSet([v, k, item]) => Ok(Value::Json(get(*v)?.as_json()?.set(
            get(*k)?.as_str()?.to_owned(),
            get(*item)?.as_json()?.clone(),
        )?)),
        Operation::JsonPush(v, item) => Ok(Value::Json(
            get(*v)?.as_json()?.push(get(*item)?.as_json()?.clone())?,
        )),
        Operation::JsonKeys(v) => {
            let keys = get(*v)?
                .as_json()?
                .keys()
                .into_iter()
                .map(Value::Str)
                .collect();
            Ok(Value::List(keys))
        }
        _ => Err(EvalFault::InvalidIr(
            "non-pure operation passed to eval_pure",
        )),
    }
}
