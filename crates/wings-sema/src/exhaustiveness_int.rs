use std::collections::HashMap;

use wings_syntax::ast::{IntPatternBound, MatchPattern};

use crate::builtin_enums::{EXIT_REASON_VARIANTS, REPLY_VARIANTS, SUBMIT_VARIANTS};
use crate::{ConstValue, EnumMap, EnumVariantFieldsSchema, Type};

pub(super) type VariantSchema<'a> = (&'a str, Vec<Type>, Option<Vec<&'a str>>);

pub(super) fn variant_schemas<'a>(
    ty: &'a Type,
    enums: &'a EnumMap,
) -> Option<Vec<VariantSchema<'a>>> {
    match ty {
        Type::ExitReason => Some(
            EXIT_REASON_VARIANTS
                .iter()
                .map(|&name| {
                    let fields = if name == "Fault" {
                        vec![Type::String]
                    } else {
                        Vec::new()
                    };
                    (name, fields, None)
                })
                .collect(),
        ),
        Type::Reply(inner) => Some(
            REPLY_VARIANTS
                .iter()
                .map(|&name| {
                    let fields = match name {
                        "Ok" => vec![(**inner).clone()],
                        "Failed" => vec![Type::ExitReason],
                        _ => Vec::new(),
                    };
                    (name, fields, None)
                })
                .collect(),
        ),
        Type::Submit(inner) => Some(
            SUBMIT_VARIANTS
                .iter()
                .map(|&name| {
                    let fields = match name {
                        "Ok" => vec![(**inner).clone()],
                        _ => Vec::new(),
                    };
                    (name, fields, None)
                })
                .collect(),
        ),
        Type::Enum(name) => {
            let entry = enums.get(name)?;
            if entry.variants.is_empty() {
                return None;
            }
            Some(
                entry
                    .variants
                    .iter()
                    .map(|v| match &v.fields {
                        EnumVariantFieldsSchema::Unit => (v.name.as_str(), Vec::new(), None),
                        EnumVariantFieldsSchema::Tuple(ts) => (v.name.as_str(), ts.clone(), None),
                        EnumVariantFieldsSchema::Named(fs) => (
                            v.name.as_str(),
                            fs.iter().map(|(_, t)| t.clone()).collect(),
                            Some(fs.iter().map(|(n, _)| n.as_str()).collect()),
                        ),
                    })
                    .collect(),
            )
        }
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ResolvedIntRange {
    Valid(i64, i64),
    Empty,
    Unresolved,
}

pub(super) fn resolve_int_bound(
    bound: &IntPatternBound,
    const_values: &HashMap<String, ConstValue>,
) -> Option<i64> {
    match bound {
        IntPatternBound::Literal(value, _) => Some(*value),
        IntPatternBound::Const(name) => match const_values.get(&name.text) {
            Some(ConstValue::Int(value)) => Some(*value),
            _ => None,
        },
    }
}

pub(super) fn resolve_int_range(
    start: &Option<IntPatternBound>,
    end: &Option<IntPatternBound>,
    inclusive: bool,
    const_values: &HashMap<String, ConstValue>,
) -> ResolvedIntRange {
    let lo = match start {
        Some(bound) => match resolve_int_bound(bound, const_values) {
            Some(value) => value,
            None => return ResolvedIntRange::Unresolved,
        },
        None => i64::MIN,
    };
    let hi = match end {
        Some(bound) => match resolve_int_bound(bound, const_values) {
            Some(value) => {
                if inclusive {
                    value
                } else if value == i64::MIN {
                    return ResolvedIntRange::Empty;
                } else {
                    value - 1
                }
            }
            None => return ResolvedIntRange::Unresolved,
        },
        None => i64::MAX,
    };
    if lo > hi {
        ResolvedIntRange::Empty
    } else {
        ResolvedIntRange::Valid(lo, hi)
    }
}

pub(super) fn pattern_int_interval(
    pattern: &MatchPattern,
    const_values: &HashMap<String, ConstValue>,
) -> Option<(i64, i64)> {
    match pattern {
        MatchPattern::Integer(value, _) => Some((*value, *value)),
        MatchPattern::Const(name) => match const_values.get(&name.text) {
            Some(ConstValue::Int(value)) => Some((*value, *value)),
            _ => None,
        },
        MatchPattern::IntRange {
            start,
            end,
            inclusive,
            ..
        } => match resolve_int_range(start, end, *inclusive, const_values) {
            ResolvedIntRange::Valid(lo, hi) => Some((lo, hi)),
            _ => None,
        },
        _ => None,
    }
}

/// Sorted, disjoint, merged closed `i64` intervals.
#[derive(Default)]
pub(super) struct IntIntervalSet {
    ranges: Vec<(i64, i64)>,
}

impl IntIntervalSet {
    pub(super) fn insert(&mut self, lo: i64, hi: i64) {
        if lo > hi {
            return;
        }
        self.ranges.push((lo, hi));
        self.ranges.sort_unstable_by_key(|&(start, _)| start);
        let mut merged: Vec<(i64, i64)> = Vec::with_capacity(self.ranges.len());
        for (start, end) in self.ranges.drain(..) {
            if let Some(last) = merged.last_mut()
                && start <= last.1.saturating_add(1)
            {
                if end > last.1 {
                    last.1 = end;
                }
                continue;
            }
            merged.push((start, end));
        }
        self.ranges = merged;
    }

    pub(super) fn contains(&self, lo: i64, hi: i64) -> bool {
        self.ranges.iter().any(|&(s, e)| s <= lo && hi <= e)
    }
}

/// Partitions `[i64::MIN, i64::MAX]` into elementary disjoint intervals aligned
/// with all endpoints in `intervals`.
pub(super) fn partition_intervals(intervals: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut points = Vec::with_capacity(intervals.len() * 2 + 1);
    points.push(i64::MIN);
    for &(lo, hi) in intervals {
        points.push(lo);
        if hi < i64::MAX {
            points.push(hi + 1);
        }
    }
    points.sort_unstable();
    points.dedup();
    let mut segments = Vec::with_capacity(points.len());
    for i in 0..points.len() {
        let lo = points[i];
        let hi = if i + 1 < points.len() {
            points[i + 1] - 1
        } else {
            i64::MAX
        };
        segments.push((lo, hi));
    }
    segments
}

pub(super) fn format_int_witness(lo: i64, hi: i64) -> String {
    if lo == hi {
        lo.to_string()
    } else if lo == i64::MIN && hi == i64::MAX {
        "_".to_string()
    } else if lo == i64::MIN {
        format!("..={hi}")
    } else if hi == i64::MAX {
        format!("{lo}..")
    } else {
        format!("{lo}..={hi}")
    }
}

pub(super) fn enum_prefix(ty: &crate::Type) -> &str {
    match ty {
        crate::Type::Enum(name) => name.as_str(),
        crate::Type::Reply(_) => "Reply",
        crate::Type::Submit(_) => "Submit",
        crate::Type::ExitReason => "ExitReason",
        _ => "",
    }
}

pub(super) fn split_witness(witness: Option<String>, count: usize) -> (Vec<String>, Vec<String>) {
    let parts: Vec<String> = witness
        .map(|s| s.split('\x1f').map(ToOwned::to_owned).collect())
        .unwrap_or_default();
    let mut head = Vec::with_capacity(count);
    for i in 0..count {
        head.push(parts.get(i).cloned().unwrap_or_else(|| "_".to_string()));
    }
    let tail = if parts.len() > count {
        parts[count..].to_vec()
    } else {
        Vec::new()
    };
    (head, tail)
}

pub(super) fn join_witness(head: String, tail: Vec<String>) -> Option<String> {
    let mut all = Vec::with_capacity(1 + tail.len());
    all.push(head);
    all.extend(tail);
    Some(all.join("\x1f"))
}
