//! Runtime value model, map keys, and fault taxonomy for the `wings-ir`
//! reference interpreter.

use wings_abi::ValueType;

use super::json::JsonValue;
use crate::Program;

pub type MapEntryList = [(MapKey, Value)];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum MapKey {
    Int(i64),
    Str(String),
    Pid(i64),
}

impl MapKey {
    pub(crate) fn from_value(value: &Value) -> Result<Self, EvalFault> {
        match value {
            Value::Int(v) => Ok(Self::Int(*v)),
            Value::Str(s) => Ok(Self::Str(s.clone())),
            Value::Pid(p) => Ok(Self::Pid(*p)),
            _ => Err(EvalFault::InvalidIr("unsupported map key type")),
        }
    }

    pub(crate) fn to_value(&self) -> Value {
        match self {
            Self::Int(v) => Value::Int(*v),
            Self::Str(s) => Value::Str(s.clone()),
            Self::Pid(p) => Value::Pid(*p),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Int(i64),
    Float(f64),
    Bool(bool),
    Unit,
    Pid(i64),
    RequestId(i64),
    Bytes(Vec<u8>),
    Str(String),
    Json(JsonValue),
    List(Vec<Value>),
    Record {
        schema: u16,
        fields: Vec<Value>,
    },
    Map {
        flags: u8,
        entries: Vec<(MapKey, Value)>,
    },
}

impl Value {
    pub fn as_int(&self) -> Result<i64, EvalFault> {
        match *self {
            Self::Int(v) => Ok(v),
            _ => Err(EvalFault::InvalidIr("expected int value")),
        }
    }

    pub fn as_float(&self) -> Result<f64, EvalFault> {
        match *self {
            Self::Float(v) => Ok(v),
            _ => Err(EvalFault::InvalidIr("expected float value")),
        }
    }

    pub fn as_bool(&self) -> Result<bool, EvalFault> {
        match *self {
            Self::Bool(v) => Ok(v),
            _ => Err(EvalFault::InvalidIr("expected bool value")),
        }
    }

    pub fn as_str(&self) -> Result<&str, EvalFault> {
        match self {
            Self::Str(s) => Ok(s.as_str()),
            _ => Err(EvalFault::InvalidIr("expected str value")),
        }
    }

    pub fn as_bytes(&self) -> Result<&[u8], EvalFault> {
        match self {
            Self::Bytes(b) => Ok(b.as_slice()),
            _ => Err(EvalFault::InvalidIr("expected bytes value")),
        }
    }

    pub fn as_list(&self) -> Result<&[Value], EvalFault> {
        match self {
            Self::List(items) => Ok(items.as_slice()),
            _ => Err(EvalFault::InvalidIr("expected list value")),
        }
    }

    pub fn as_record_fields(&self) -> Result<&[Value], EvalFault> {
        match self {
            Self::Record { fields, .. } => Ok(fields.as_slice()),
            _ => Err(EvalFault::InvalidIr("expected record value")),
        }
    }

    pub fn as_map(&self) -> Result<(u8, &MapEntryList), EvalFault> {
        match self {
            Self::Map { flags, entries } => Ok((*flags, entries.as_slice())),
            _ => Err(EvalFault::InvalidIr("expected map value")),
        }
    }

    pub(crate) fn as_json(&self) -> Result<&JsonValue, EvalFault> {
        match self {
            Self::Json(v) => Ok(v),
            _ => Err(EvalFault::InvalidIr("expected json value")),
        }
    }

    /// Renders canonical JSON text when this value is `Value::Json`.
    pub fn render_json(&self) -> Option<String> {
        match self {
            Self::Json(v) => Some(v.render()),
            _ => None,
        }
    }

    /// Structural comparison treating `NaN == NaN` and ignoring map iteration order.
    pub fn semantically_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Float(a), Self::Float(b)) => {
                (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
            }
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Unit, Self::Unit) => true,
            (Self::Pid(a), Self::Pid(b)) | (Self::RequestId(a), Self::RequestId(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::Json(a), Self::Json(b)) => a.render() == b.render(),
            (Self::List(a), Self::List(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.semantically_eq(y))
            }
            (
                Self::Record {
                    schema: sa,
                    fields: fa,
                },
                Self::Record {
                    schema: sb,
                    fields: fb,
                },
            ) => {
                sa == sb
                    && fa.len() == fb.len()
                    && fa.iter().zip(fb).all(|(x, y)| x.semantically_eq(y))
            }
            (
                Self::Map {
                    flags: fa,
                    entries: ea,
                },
                Self::Map {
                    flags: fb,
                    entries: eb,
                },
            ) => {
                fa == fb
                    && ea.len() == eb.len()
                    && ea.iter().all(|(k, v)| {
                        eb.iter()
                            .find(|(kb, _)| kb == k)
                            .is_some_and(|(_, vb)| v.semantically_eq(vb))
                    })
            }
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EvalFault {
    Overflow,
    DivisionByZero,
    InvalidBytes,
    InvalidString,
    InvalidStringIndex,
    InvalidJson,
    EmptyList,
    MapMissingKey,
    ExplicitFail(Option<String>),
    StackExhausted,
    BudgetExhausted,
    UnsupportedEffect(&'static str),
    InvalidIr(&'static str),
}

impl EvalFault {
    /// Coarse fault category matching the compiled runtime's ABI fault statuses.
    pub fn abi_status(&self) -> Option<u32> {
        Some(match self {
            Self::Overflow => wings_abi::STATUS_OVERFLOW,
            Self::DivisionByZero => wings_abi::STATUS_DIVISION_BY_ZERO,
            Self::InvalidBytes => wings_abi::STATUS_INVALID_BYTES,
            Self::InvalidString => wings_abi::STATUS_INVALID_STRING,
            Self::InvalidStringIndex => wings_abi::STATUS_INVALID_STRING_INDEX,
            Self::EmptyList => wings_abi::STATUS_EMPTY_LIST,
            Self::ExplicitFail(_) => wings_abi::STATUS_FAILED,
            Self::StackExhausted => wings_abi::STATUS_STACK_EXHAUSTED,
            Self::BudgetExhausted => wings_abi::STATUS_BUDGET_EXHAUSTED,
            Self::InvalidJson | Self::MapMissingKey => wings_abi::STATUS_INVALID_ROOT,
            Self::UnsupportedEffect(_) | Self::InvalidIr(_) => return None,
        })
    }
}

pub(crate) fn default_value_for_type(program: &Program, ty: ValueType) -> Result<Value, EvalFault> {
    Ok(match ty {
        ValueType::Int => Value::Int(0),
        ValueType::Float => Value::Float(0.0),
        ValueType::Bool => Value::Bool(false),
        ValueType::Unit => Value::Unit,
        ValueType::Pid => Value::Pid(0),
        ValueType::RequestId => Value::RequestId(0),
        ValueType::BytesRef => Value::Bytes(Vec::new()),
        ValueType::StringRef => Value::Str(String::new()),
        ValueType::JsonRef => Value::Json(JsonValue::Null),
        ValueType::ListRef(_) => Value::List(Vec::new()),
        ValueType::MapRef(idx) => {
            let schema = program
                .schemas
                .maps
                .get(usize::from(idx))
                .ok_or(EvalFault::InvalidIr("missing map schema"))?;
            let mut flags = 0u8;
            if schema.key == ValueType::StringRef {
                flags |= 1;
            }
            if schema.value.is_reference() {
                flags |= 2;
            }
            Value::Map {
                flags,
                entries: Vec::new(),
            }
        }
        ValueType::RecordRef(schema) => {
            let record = program
                .schemas
                .records
                .get(usize::from(schema))
                .ok_or(EvalFault::InvalidIr("missing record schema"))?;
            let mut fields = Vec::with_capacity(record.fields.len());
            for &(_, field_ty) in &record.fields {
                fields.push(default_value_for_type(program, field_ty)?);
            }
            Value::Record { schema, fields }
        }
    })
}

pub(super) fn eval_binary(
    op: crate::Operator,
    left: &Value,
    right: &Value,
) -> Result<Value, EvalFault> {
    use crate::Operator;
    match (left, right) {
        (Value::Int(a), Value::Int(b)) => {
            let res = match op {
                Operator::Add => a.checked_add(*b).ok_or(EvalFault::Overflow)?,
                Operator::Subtract => a.checked_sub(*b).ok_or(EvalFault::Overflow)?,
                Operator::Multiply => a.checked_mul(*b).ok_or(EvalFault::Overflow)?,
                Operator::Divide => {
                    if *b == 0 {
                        return Err(EvalFault::DivisionByZero);
                    }
                    a.checked_div(*b).ok_or(EvalFault::Overflow)?
                }
                Operator::Remainder => {
                    if *b == 0 {
                        return Err(EvalFault::DivisionByZero);
                    }
                    a.checked_rem(*b).ok_or(EvalFault::Overflow)?
                }
                Operator::BitAnd => a & b,
                Operator::BitOr => a | b,
                Operator::BitXor => a ^ b,
                Operator::Shl => {
                    if !(0..64).contains(b) {
                        return Err(EvalFault::Overflow);
                    }
                    a.wrapping_shl(*b as u32)
                }
                Operator::Shr => {
                    if !(0..64).contains(b) {
                        return Err(EvalFault::Overflow);
                    }
                    a.wrapping_shr(*b as u32)
                }
            };
            Ok(Value::Int(res))
        }
        (Value::Float(a), Value::Float(b)) => {
            let res = match op {
                Operator::Add => a + b,
                Operator::Subtract => a - b,
                Operator::Multiply => a * b,
                Operator::Divide => a / b,
                _ => return Err(EvalFault::InvalidIr("invalid float binary operator")),
            };
            Ok(Value::Float(res))
        }
        _ => Err(EvalFault::InvalidIr("binary operand type mismatch")),
    }
}

pub(super) fn eval_compare(
    cmp: crate::Comparison,
    left: &Value,
    right: &Value,
) -> Result<Value, EvalFault> {
    use crate::Comparison;
    let result = match (left, right) {
        (Value::Int(a), Value::Int(b)) => match cmp {
            Comparison::Equal => a == b,
            Comparison::NotEqual => a != b,
            Comparison::Less => a < b,
            Comparison::LessEqual => a <= b,
            Comparison::Greater => a > b,
            Comparison::GreaterEqual => a >= b,
        },
        (Value::Float(a), Value::Float(b)) => match cmp {
            Comparison::Equal => a == b,
            Comparison::NotEqual => a != b,
            Comparison::Less => a < b,
            Comparison::LessEqual => a <= b,
            Comparison::Greater => a > b,
            Comparison::GreaterEqual => a >= b,
        },
        (Value::Bool(a), Value::Bool(b)) => match cmp {
            Comparison::Equal => a == b,
            Comparison::NotEqual => a != b,
            _ => return Err(EvalFault::InvalidIr("ordered comparison on bool")),
        },
        (Value::Unit, Value::Unit) => match cmp {
            Comparison::Equal => true,
            Comparison::NotEqual => false,
            _ => return Err(EvalFault::InvalidIr("ordered comparison on unit")),
        },
        (Value::Pid(a), Value::Pid(b)) | (Value::RequestId(a), Value::RequestId(b)) => match cmp {
            Comparison::Equal => a == b,
            Comparison::NotEqual => a != b,
            _ => return Err(EvalFault::InvalidIr("ordered comparison on handle")),
        },
        _ => return Err(EvalFault::InvalidIr("comparison operand type mismatch")),
    };
    Ok(Value::Bool(result))
}
