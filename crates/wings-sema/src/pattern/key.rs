use crate::exhaustiveness::int::{ResolvedIntRange, resolve_int_range};
use crate::*;
use wings_syntax::ast::{ByteIntWidth, BytePatternKind, BytePatternLength};

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PatternCase<'pattern> {
    Fallback,
    Null,
    NonNull,
    Integer(i64),
    Boolean(bool),
    Float(u64),
    String(&'pattern str),
    EmptyList,
    NonemptyList,
    EnumVariant(&'pattern str),
}

fn float_key(value: f64) -> u64 {
    if value == 0.0 {
        0.0f64.to_bits()
    } else {
        value.to_bits()
    }
}

fn pattern_is_nested_irrefutable(pattern: &MatchPattern) -> bool {
    matches!(
        pattern,
        MatchPattern::Wildcard(_) | MatchPattern::Binding(_)
    )
}

fn enum_args_irrefutable(args: &EnumPatternArgs) -> bool {
    match args {
        EnumPatternArgs::Unit => true,
        EnumPatternArgs::Tuple(pats) => pats.iter().all(pattern_is_nested_irrefutable),
        EnumPatternArgs::Named(fields) => {
            fields.iter().all(|(_, p)| pattern_is_nested_irrefutable(p))
        }
    }
}

pub(crate) fn pattern_case<'pattern>(
    pattern: &'pattern MatchPattern,
    scrutinee_ty: &Type,
    const_values: &HashMap<String, ConstValue>,
) -> Option<PatternCase<'pattern>> {
    match pattern {
        MatchPattern::Wildcard(_) => Some(PatternCase::Fallback),
        MatchPattern::Bytes(parts, _) => {
            let rest = matches!(parts.as_slice(), [p] if matches!(p.kind, BytePatternKind::RestBytes { .. }));
            rest.then_some(PatternCase::Fallback)
        }
        MatchPattern::Binding(_) => {
            if matches!(scrutinee_ty, Type::Optional(_)) {
                Some(PatternCase::NonNull)
            } else {
                Some(PatternCase::Fallback)
            }
        }
        MatchPattern::Const(name) => match const_values.get(&name.text) {
            Some(ConstValue::Int(value)) => Some(PatternCase::Integer(*value)),
            Some(ConstValue::Bool(value)) => Some(PatternCase::Boolean(*value)),
            Some(ConstValue::Float(value)) => Some(PatternCase::Float(float_key(*value))),
            _ => None,
        },
        MatchPattern::Null(_) => Some(PatternCase::Null),
        MatchPattern::Integer(value, _) => Some(PatternCase::Integer(*value)),
        MatchPattern::IntRange { .. }
        | MatchPattern::Tuple { .. }
        | MatchPattern::Struct { .. } => None,
        MatchPattern::Boolean(value, _) => Some(PatternCase::Boolean(*value)),
        MatchPattern::Float(value, _) => Some(PatternCase::Float(float_key(*value))),
        MatchPattern::String(value, _) => Some(PatternCase::String(value)),
        MatchPattern::EmptyList(_) => Some(PatternCase::EmptyList),
        MatchPattern::ConsList { head, tail, .. } => {
            if pattern_is_nested_irrefutable(head) && pattern_is_nested_irrefutable(tail) {
                Some(PatternCase::NonemptyList)
            } else {
                None
            }
        }
        MatchPattern::Or { .. } => None,
        MatchPattern::EnumVariant { variant, args, .. } => {
            if enum_args_irrefutable(args) {
                Some(PatternCase::EnumVariant(&variant.text))
            } else {
                None
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) enum BytePatternKey<'pattern> {
    Int(ByteIntWidth),
    IntLiteral(ByteIntWidth, i64),
    IntConst(ByteIntWidth, &'pattern str),
    Enum(&'pattern str),
    BytesLiteral(&'pattern [u8]),
    SizedConst(i64),
    SizedName(&'pattern str),
    Rest,
}

/// Span- and binding-name-insensitive pattern shape used to detect repeated
/// nested arms that do not have a shallow `PatternCase`.
#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) enum PatternKey<'pattern> {
    Bytes(Vec<BytePatternKey<'pattern>>),
    Wildcard,
    Null,
    Integer(i64),
    IntRange(i64, i64),
    Boolean(bool),
    Float(u64),
    String(&'pattern str),
    EmptyList,
    ConsList(Box<PatternKey<'pattern>>, Box<PatternKey<'pattern>>),
    Tuple(Vec<PatternKey<'pattern>>),
    Struct(&'pattern str, Vec<(&'pattern str, PatternKey<'pattern>)>),
    Or(Vec<PatternKey<'pattern>>),
    EnumVariant(&'pattern str, &'pattern str, EnumArgsKey<'pattern>),
}

#[derive(Debug, PartialEq, Eq, Hash)]
pub(crate) enum EnumArgsKey<'pattern> {
    Unit,
    Tuple(Vec<PatternKey<'pattern>>),
    Named(Vec<(&'pattern str, PatternKey<'pattern>)>),
}

pub(crate) fn pattern_key<'pattern>(
    pattern: &'pattern MatchPattern,
    const_values: &HashMap<String, ConstValue>,
) -> PatternKey<'pattern> {
    match pattern {
        MatchPattern::Wildcard(_) | MatchPattern::Binding(_) => PatternKey::Wildcard,
        MatchPattern::Const(name) => match const_values.get(&name.text) {
            Some(ConstValue::Int(value)) => PatternKey::Integer(*value),
            Some(ConstValue::Bool(value)) => PatternKey::Boolean(*value),
            Some(ConstValue::Float(value)) => PatternKey::Float(float_key(*value)),
            _ => PatternKey::Wildcard,
        },
        MatchPattern::Bytes(parts, _) => PatternKey::Bytes(
            parts
                .iter()
                .map(|part| match &part.kind {
                    BytePatternKind::Int { width, .. } => BytePatternKey::Int(*width),
                    BytePatternKind::IntLiteral { width, value } => {
                        BytePatternKey::IntLiteral(*width, *value)
                    }
                    BytePatternKind::IntConst { width, name } => {
                        if let Some(ConstValue::Int(value)) = const_values.get(&name.text) {
                            BytePatternKey::IntLiteral(*width, *value)
                        } else {
                            BytePatternKey::IntConst(*width, &name.text)
                        }
                    }
                    BytePatternKind::Enum { enum_name, .. } => {
                        BytePatternKey::Enum(&enum_name.text)
                    }
                    BytePatternKind::BytesLiteral(bytes) => BytePatternKey::BytesLiteral(bytes),
                    BytePatternKind::SizedBytes { length, .. } => match length {
                        BytePatternLength::Const(v, _) => BytePatternKey::SizedConst(*v),
                        BytePatternLength::Name(n) => BytePatternKey::SizedName(&n.text),
                    },
                    BytePatternKind::RestBytes { .. } => BytePatternKey::Rest,
                })
                .collect(),
        ),
        MatchPattern::Null(_) => PatternKey::Null,
        MatchPattern::Integer(value, _) => PatternKey::Integer(*value),
        MatchPattern::IntRange {
            start,
            end,
            inclusive,
            ..
        } => match resolve_int_range(start, end, *inclusive, const_values) {
            ResolvedIntRange::Valid(lo, hi) if lo == hi => PatternKey::Integer(lo),
            ResolvedIntRange::Valid(lo, hi) => PatternKey::IntRange(lo, hi),
            _ => PatternKey::Wildcard,
        },
        MatchPattern::Boolean(value, _) => PatternKey::Boolean(*value),
        MatchPattern::Float(value, _) => PatternKey::Float(float_key(*value)),
        MatchPattern::String(value, _) => PatternKey::String(value),
        MatchPattern::EmptyList(_) => PatternKey::EmptyList,
        MatchPattern::ConsList { head, tail, .. } => PatternKey::ConsList(
            Box::new(pattern_key(head, const_values)),
            Box::new(pattern_key(tail, const_values)),
        ),
        MatchPattern::Tuple { elements, .. } => PatternKey::Tuple(
            elements
                .iter()
                .map(|p| pattern_key(p, const_values))
                .collect(),
        ),
        MatchPattern::Struct { name, fields, .. } => {
            let mut fields: Vec<_> = fields
                .iter()
                .map(|(fname, pat)| (fname.text.as_str(), pattern_key(pat, const_values)))
                .collect();
            fields.sort_unstable_by(|left, right| left.0.cmp(right.0));
            PatternKey::Struct(&name.text, fields)
        }
        MatchPattern::Or { patterns, .. } => PatternKey::Or(
            patterns
                .iter()
                .map(|p| pattern_key(p, const_values))
                .collect(),
        ),
        MatchPattern::EnumVariant {
            enum_name,
            variant,
            args,
            ..
        } => {
            let args = match args {
                EnumPatternArgs::Unit => EnumArgsKey::Unit,
                EnumPatternArgs::Tuple(patterns) => EnumArgsKey::Tuple(
                    patterns
                        .iter()
                        .map(|p| pattern_key(p, const_values))
                        .collect(),
                ),
                EnumPatternArgs::Named(fields) => {
                    let mut fields: Vec<_> = fields
                        .iter()
                        .map(|(name, pattern)| {
                            (name.text.as_str(), pattern_key(pattern, const_values))
                        })
                        .collect();
                    fields.sort_unstable_by(|left, right| left.0.cmp(right.0));
                    EnumArgsKey::Named(fields)
                }
            };
            PatternKey::EnumVariant(&enum_name.text, &variant.text, args)
        }
    }
}
