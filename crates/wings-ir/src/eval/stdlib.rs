//! Pure Safe Rust evaluation of all `wings_stdlib::Runtime` operations.

use wings_abi::ValueType;
use wings_stdlib::Runtime;

use super::{EvalFault, Value, default_value_for_type};
use crate::Program;

pub(super) fn make_opt(
    program: &Program,
    result_ty: ValueType,
    payload: Option<Value>,
) -> Result<Value, EvalFault> {
    let ValueType::RecordRef(schema) = result_ty else {
        return Err(EvalFault::InvalidIr(
            "expected RecordRef for optional result",
        ));
    };
    let record = program
        .schemas
        .records
        .get(usize::from(schema))
        .ok_or(EvalFault::InvalidIr("missing optional record schema"))?;
    let inner_ty = record
        .fields
        .get(1)
        .map(|(_, ty)| *ty)
        .ok_or(EvalFault::InvalidIr("malformed optional record schema"))?;
    let (present, value) = match payload {
        Some(v) => (true, v),
        None => (false, default_value_for_type(program, inner_ty)?),
    };
    Ok(Value::Record {
        schema,
        fields: vec![Value::Bool(present), value],
    })
}

pub(super) fn eval_stdlib(
    program: &Program,
    function: Runtime,
    args: &[Value],
    result_ty: ValueType,
) -> Result<Value, EvalFault> {
    use Runtime::*;
    match function {
        Trim => Ok(Value::Str(args[0].as_str()?.trim().to_owned())),
        TrimStart => Ok(Value::Str(args[0].as_str()?.trim_start().to_owned())),
        TrimEnd => Ok(Value::Str(args[0].as_str()?.trim_end().to_owned())),
        Contains => Ok(Value::Bool(args[0].as_str()?.contains(args[1].as_str()?))),
        StartsWith => Ok(Value::Bool(
            args[0].as_str()?.starts_with(args[1].as_str()?),
        )),
        EndsWith => Ok(Value::Bool(args[0].as_str()?.ends_with(args[1].as_str()?))),
        Split => {
            let text = args[0].as_str()?;
            let sep = args[1].as_str()?;
            if sep.is_empty() {
                return Err(EvalFault::InvalidString);
            }
            let parts: Vec<Value> = text.split(sep).map(|s| Value::Str(s.to_owned())).collect();
            if parts.len() > 1024 {
                return Err(EvalFault::InvalidString);
            }
            Ok(Value::List(parts))
        }
        Replace => {
            let text = args[0].as_str()?;
            let from = args[1].as_str()?;
            let to = args[2].as_str()?;
            if from.is_empty() {
                return Err(EvalFault::InvalidString);
            }
            Ok(Value::Str(text.replace(from, to)))
        }
        Lowercase => {
            let s = args[0].as_str()?;
            let mut out = Vec::new();
            wings_stdlib::text::write_case_chunk(wings_stdlib::text::Case::Lower, s, |b| {
                out.extend_from_slice(b);
            });
            let text = String::from_utf8(out).map_err(|_| EvalFault::InvalidString)?;
            Ok(Value::Str(text))
        }
        Uppercase => {
            let s = args[0].as_str()?;
            let mut out = Vec::new();
            wings_stdlib::text::write_case_chunk(wings_stdlib::text::Case::Upper, s, |b| {
                out.extend_from_slice(b);
            });
            let text = String::from_utf8(out).map_err(|_| EvalFault::InvalidString)?;
            Ok(Value::Str(text))
        }
        ParseInt => {
            let parsed = wings_stdlib::number::parse_integer(args[0].as_str()?.as_bytes());
            make_opt(program, result_ty, parsed.map(Value::Int))
        }
        ParseRadix => {
            let parsed =
                wings_stdlib::number::parse_radix(args[0].as_str()?.as_bytes(), args[1].as_int()?);
            make_opt(program, result_ty, parsed.map(Value::Int))
        }
        ParseFloat => {
            let parsed = wings_stdlib::number::parse_float(args[0].as_str()?.as_bytes());
            make_opt(program, result_ty, parsed.map(Value::Float))
        }
        IntAbs => {
            let v = wings_stdlib::number::integer(IntAbs, [args[0].as_int()?, 0, 0])
                .ok_or(EvalFault::Overflow)?;
            Ok(Value::Int(v))
        }
        IntMin | IntMax => {
            let v =
                wings_stdlib::number::integer(function, [args[0].as_int()?, args[1].as_int()?, 0])
                    .ok_or(EvalFault::Overflow)?;
            Ok(Value::Int(v))
        }
        IntClamp => {
            let v = wings_stdlib::number::integer(
                IntClamp,
                [args[0].as_int()?, args[1].as_int()?, args[2].as_int()?],
            )
            .ok_or(EvalFault::Overflow)?;
            Ok(Value::Int(v))
        }
        IntCheckedAdd | IntCheckedMul => {
            let v =
                wings_stdlib::number::integer(function, [args[0].as_int()?, args[1].as_int()?, 0]);
            make_opt(program, result_ty, v.map(Value::Int))
        }
        FloatAbs | FloatFloor | FloatCeil | FloatRound => {
            let v = wings_stdlib::number::float(function, [args[0].as_float()?, 0.0, 0.0])
                .ok_or(EvalFault::Overflow)?;
            Ok(Value::Float(v))
        }
        FloatSqrt => {
            let v = wings_stdlib::number::float(FloatSqrt, [args[0].as_float()?, 0.0, 0.0]);
            make_opt(program, result_ty, v.map(Value::Float))
        }
        FloatMin | FloatMax => {
            let v = wings_stdlib::number::float(
                function,
                [args[0].as_float()?, args[1].as_float()?, 0.0],
            )
            .ok_or(EvalFault::Overflow)?;
            Ok(Value::Float(v))
        }
        FloatClamp => {
            let v = wings_stdlib::number::float(
                FloatClamp,
                [
                    args[0].as_float()?,
                    args[1].as_float()?,
                    args[2].as_float()?,
                ],
            )
            .ok_or(EvalFault::Overflow)?;
            Ok(Value::Float(v))
        }
        FloatIsFinite => Ok(Value::Bool(args[0].as_float()?.is_finite())),
        BytesContains => {
            let hay = args[0].as_bytes()?;
            let needle = args[1].as_bytes()?;
            let found = needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle);
            Ok(Value::Bool(found))
        }
        BytesStarts => Ok(Value::Bool(
            args[0].as_bytes()?.starts_with(args[1].as_bytes()?),
        )),
        BytesEnds => Ok(Value::Bool(
            args[0].as_bytes()?.ends_with(args[1].as_bytes()?),
        )),
        Hex | Base64 | Base64Url | Url => {
            let mut src = args[0].as_bytes()?;
            let mut out = Vec::new();
            while !src.is_empty() {
                let used = wings_stdlib::encoding::chunk(function, src, |chunk| {
                    out.extend_from_slice(chunk);
                })
                .ok_or(EvalFault::InvalidBytes)?;
                src = &src[used..];
            }
            let text = String::from_utf8(out).map_err(|_| EvalFault::InvalidString)?;
            Ok(Value::Str(text))
        }
        FromHex | FromBase64 | FromBase64Url | FromUrl => {
            let mut src = args[0].as_str()?.as_bytes();
            let mut out = Vec::new();
            let mut ok = true;
            while !src.is_empty() {
                match wings_stdlib::encoding::chunk(function, src, |chunk| {
                    out.extend_from_slice(chunk);
                }) {
                    Some(used) if used > 0 => src = &src[used..],
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            make_opt(program, result_ty, ok.then_some(Value::Bytes(out)))
        }
        Sha256 => Ok(Value::Bytes(
            wings_stdlib::crypto::Sha256::digest(args[0].as_bytes()?).to_vec(),
        )),
        HmacSha256 => Ok(Value::Bytes(
            wings_stdlib::crypto::HmacSha256::mac(args[1].as_bytes()?, args[0].as_bytes()?)
                .to_vec(),
        )),
        ConstantTimeEq => Ok(Value::Bool(wings_stdlib::crypto::ct_eq(
            args[0].as_bytes()?,
            args[1].as_bytes()?,
        ))),
        Join => {
            let list = args[0].as_list()?;
            let sep = args[1].as_str()?;
            let mut out = String::new();
            for (idx, item) in list.iter().enumerate() {
                if idx > 0 {
                    out.push_str(sep);
                }
                out.push_str(item.as_str()?);
            }
            Ok(Value::Str(out))
        }
        IndexOf => {
            let hay = args[0].as_str()?;
            let needle = args[1].as_str()?;
            let found = hay
                .find(needle)
                .map(|byte_idx| hay[..byte_idx].chars().count() as i64);
            make_opt(program, result_ty, found.map(Value::Int))
        }
        BytesIndexOf => {
            let hay = args[0].as_bytes()?;
            let needle = args[1].as_bytes()?;
            let found = if needle.is_empty() {
                Some(0i64)
            } else {
                hay.windows(needle.len())
                    .position(|w| w == needle)
                    .map(|pos| pos as i64)
            };
            make_opt(program, result_ty, found.map(Value::Int))
        }
        ByteLen => Ok(Value::Int(args[0].as_str()?.len() as i64)),
        BytesTryToStr => {
            let decoded = std::str::from_utf8(args[0].as_bytes()?)
                .ok()
                .map(|s| Value::Str(s.to_owned()));
            make_opt(program, result_ty, decoded)
        }
        StripPrefix => {
            let stripped = args[0]
                .as_str()?
                .strip_prefix(args[1].as_str()?)
                .map(|s| Value::Str(s.to_owned()));
            make_opt(program, result_ty, stripped)
        }
        StripSuffix => {
            let stripped = args[0]
                .as_str()?
                .strip_suffix(args[1].as_str()?)
                .map(|s| Value::Str(s.to_owned()));
            make_opt(program, result_ty, stripped)
        }
    }
}
