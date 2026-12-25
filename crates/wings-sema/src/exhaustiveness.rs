use super::exhaustiveness_int::{
    enum_prefix, format_int_witness, join_witness, partition_intervals, pattern_int_interval,
    split_witness, variant_schemas,
};
use super::*;

type StructMap = HashMap<String, (usize, Vec<(String, Type)>)>;

struct CoverageCtx<'a> {
    enums: &'a EnumMap,
    structs: &'a StructMap,
    const_values: &'a HashMap<String, ConstValue>,
}

#[derive(Clone, Copy)]
enum PatCell<'p> {
    Wild,
    Pat(&'p MatchPattern),
}

fn is_wild_for(cell: PatCell<'_>, ty: &Type, is_top_level: bool) -> bool {
    match cell {
        PatCell::Wild => true,
        PatCell::Pat(MatchPattern::Wildcard(_)) => true,
        PatCell::Pat(MatchPattern::Binding(_)) => {
            !(is_top_level && matches!(ty, Type::Optional(_)))
        }
        _ => false,
    }
}

fn specialize_enum_row<'p>(
    row: &[PatCell<'p>],
    ty: &Type,
    is_top_level: bool,
    variant_name: &str,
    field_count: usize,
    named_fields: Option<&[&str]>,
) -> Option<Vec<PatCell<'p>>> {
    if is_wild_for(row[0], ty, is_top_level) {
        let mut next = Vec::with_capacity(field_count + row.len() - 1);
        next.resize(field_count, PatCell::Wild);
        next.extend_from_slice(&row[1..]);
        return Some(next);
    }
    let PatCell::Pat(MatchPattern::EnumVariant { variant, args, .. }) = row[0] else {
        return None;
    };
    if variant.text != variant_name {
        return None;
    }
    let mut next = Vec::with_capacity(field_count + row.len() - 1);
    match args {
        EnumPatternArgs::Unit if field_count == 0 => {}
        EnumPatternArgs::Tuple(pats) if pats.len() == field_count => {
            for p in pats {
                next.push(PatCell::Pat(p));
            }
        }
        EnumPatternArgs::Named(fields) => {
            let schema_names = named_fields?;
            for &fname in schema_names {
                if let Some((_, p)) = fields.iter().find(|(n, _)| n.text == fname) {
                    next.push(PatCell::Pat(p));
                } else {
                    next.push(PatCell::Wild);
                }
            }
        }
        _ => return None,
    }
    next.extend_from_slice(&row[1..]);
    Some(next)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PatternCoverage {
    Exhaustive,
    NonExhaustive(Option<String>),
    /// The analysis budget was exhausted. This must not be reported as a
    /// proven missing case or as proof that a later arm is unreachable.
    Unknown,
}

use PatternCoverage::{Exhaustive, NonExhaustive, Unknown};

fn combine_coverage(acc: PatternCoverage, next: PatternCoverage) -> PatternCoverage {
    match (acc, next) {
        (NonExhaustive(w), _) => NonExhaustive(w),
        (_, NonExhaustive(w)) => NonExhaustive(w),
        (Unknown, _) | (_, Unknown) => Unknown,
        _ => Exhaustive,
    }
}

fn wrap_witness(cov: PatternCoverage, head: String) -> PatternCoverage {
    match cov {
        NonExhaustive(w) => {
            let (_, tail) = split_witness(w, 0);
            NonExhaustive(join_witness(head, tail))
        }
        other => other,
    }
}

const MAX_EXPANSION_BUDGET: usize = 2048;

fn expand_or_rows<'p>(
    rows: &[Vec<PatCell<'p>>],
    budget: &mut usize,
) -> Option<Vec<Vec<PatCell<'p>>>> {
    let mut expanded = Vec::with_capacity(rows.len());
    for row in rows {
        if let Some(PatCell::Pat(MatchPattern::Or { patterns, .. })) = row.first() {
            let mut stack: Vec<&'p MatchPattern> = patterns.iter().rev().collect();
            while let Some(pat) = stack.pop() {
                if *budget == 0 {
                    return None;
                }
                *budget -= 1;
                if let MatchPattern::Or {
                    patterns: inner, ..
                } = pat
                {
                    for sub in inner.iter().rev() {
                        stack.push(sub);
                    }
                } else {
                    let mut next = Vec::with_capacity(row.len());
                    next.push(PatCell::Pat(pat));
                    next.extend_from_slice(&row[1..]);
                    expanded.push(next);
                }
            }
        } else {
            expanded.push(row.clone());
        }
    }
    Some(expanded)
}

fn matrix_coverage<'p>(
    rows: &[Vec<PatCell<'p>>],
    types: &[(Type, bool)],
    ctx: &CoverageCtx<'_>,
    depth: usize,
    budget: &mut usize,
) -> PatternCoverage {
    if rows.is_empty() {
        let witness = vec!["_"; types.len()].join("\x1f");
        return NonExhaustive(Some(witness));
    }
    if types.is_empty() {
        return Exhaustive;
    }
    if depth > 32 || *budget == 0 {
        return Unknown;
    }
    *budget -= 1;
    let Some(rows) = expand_or_rows(rows, budget) else {
        return Unknown;
    };
    let (ref ty, is_top_level) = types[0];
    let rest_types = &types[1..];
    if rows.iter().all(|r| is_wild_for(r[0], ty, is_top_level)) {
        let sub: Vec<_> = rows.iter().map(|r| r[1..].to_vec()).collect();
        return wrap_witness(
            matrix_coverage(&sub, rest_types, ctx, depth, budget),
            "_".to_string(),
        );
    }
    match ty {
        Type::Bool => {
            let mut coverage = Exhaustive;
            for b in [true, false] {
                let sub: Vec<_> = rows
                    .iter()
                    .filter(|r| {
                        is_wild_for(r[0], ty, is_top_level)
                            || matches!(r[0], PatCell::Pat(MatchPattern::Boolean(v, _)) if *v == b)
                            || matches!(
                                r[0],
                                PatCell::Pat(MatchPattern::Const(name))
                                    if matches!(ctx.const_values.get(&name.text), Some(ConstValue::Bool(v)) if *v == b)
                            )
                    })
                    .map(|r| r[1..].to_vec())
                    .collect();
                let next = wrap_witness(
                    matrix_coverage(&sub, rest_types, ctx, depth + 1, budget),
                    b.to_string(),
                );
                coverage = combine_coverage(coverage, next);
                if matches!(coverage, NonExhaustive(_)) {
                    break;
                }
            }
            coverage
        }
        Type::Int => {
            let intervals: Vec<(i64, i64)> = rows
                .iter()
                .filter_map(|r| match r[0] {
                    PatCell::Pat(p) => pattern_int_interval(p, ctx.const_values),
                    PatCell::Wild => None,
                })
                .collect();
            if intervals.is_empty() {
                let sub: Vec<_> = rows
                    .iter()
                    .filter(|r| is_wild_for(r[0], ty, is_top_level))
                    .map(|r| r[1..].to_vec())
                    .collect();
                return wrap_witness(
                    matrix_coverage(&sub, rest_types, ctx, depth + 1, budget),
                    "_".to_string(),
                );
            }
            let segments = partition_intervals(&intervals);
            let mut coverage = Exhaustive;
            for (seg_lo, seg_hi) in segments {
                let sub: Vec<_> = rows
                    .iter()
                    .filter(|r| {
                        is_wild_for(r[0], ty, is_top_level)
                            || matches!(r[0], PatCell::Pat(p) if pattern_int_interval(p, ctx.const_values).is_some_and(|(lo, hi)| lo <= seg_lo && seg_hi <= hi))
                    })
                    .map(|r| r[1..].to_vec())
                    .collect();
                let next = wrap_witness(
                    matrix_coverage(&sub, rest_types, ctx, depth + 1, budget),
                    format_int_witness(seg_lo, seg_hi),
                );
                coverage = combine_coverage(coverage, next);
                if matches!(coverage, NonExhaustive(_)) {
                    break;
                }
            }
            coverage
        }
        Type::Tuple(elem_tys) => {
            let arity = elem_tys.len();
            let sub: Vec<_> = rows
                .iter()
                .filter_map(|r| {
                    if is_wild_for(r[0], ty, is_top_level) {
                        let mut next = Vec::with_capacity(arity + r.len() - 1);
                        next.resize(arity, PatCell::Wild);
                        next.extend_from_slice(&r[1..]);
                        Some(next)
                    } else if let PatCell::Pat(MatchPattern::Tuple { elements, .. }) = r[0] {
                        if elements.len() != arity {
                            return None;
                        }
                        let mut next = Vec::with_capacity(arity + r.len() - 1);
                        next.extend(elements.iter().map(PatCell::Pat));
                        next.extend_from_slice(&r[1..]);
                        Some(next)
                    } else {
                        None
                    }
                })
                .collect();
            let mut sub_types = Vec::with_capacity(arity + rest_types.len());
            sub_types.extend(elem_tys.iter().cloned().map(|t| (t, false)));
            sub_types.extend_from_slice(rest_types);
            match matrix_coverage(&sub, &sub_types, ctx, depth + 1, budget) {
                NonExhaustive(w) => {
                    let (elems, tail) = split_witness(w, arity);
                    NonExhaustive(join_witness(format!("({})", elems.join(", ")), tail))
                }
                other => other,
            }
        }
        Type::Struct(struct_name) => {
            let Some((_, fields)) = ctx.structs.get(struct_name) else {
                return NonExhaustive(Some("_".to_string()));
            };
            let arity = fields.len();
            let sub: Vec<_> = rows
                .iter()
                .filter_map(|r| {
                    if is_wild_for(r[0], ty, is_top_level) {
                        let mut next = Vec::with_capacity(arity + r.len() - 1);
                        next.resize(arity, PatCell::Wild);
                        next.extend_from_slice(&r[1..]);
                        Some(next)
                    } else if let PatCell::Pat(MatchPattern::Struct {
                        name,
                        fields: pat_fields,
                        ..
                    }) = r[0]
                    {
                        if name.text != *struct_name {
                            return None;
                        }
                        let mut next = Vec::with_capacity(arity + r.len() - 1);
                        for (fname, _) in fields {
                            if let Some((_, p)) = pat_fields.iter().find(|(n, _)| n.text == *fname)
                            {
                                next.push(PatCell::Pat(p));
                            } else {
                                next.push(PatCell::Wild);
                            }
                        }
                        next.extend_from_slice(&r[1..]);
                        Some(next)
                    } else {
                        None
                    }
                })
                .collect();
            let mut sub_types = Vec::with_capacity(arity + rest_types.len());
            sub_types.extend(fields.iter().map(|(_, t)| (t.clone(), false)));
            sub_types.extend_from_slice(rest_types);
            match matrix_coverage(&sub, &sub_types, ctx, depth + 1, budget) {
                NonExhaustive(w) => {
                    let (fvals, tail) = split_witness(w, arity);
                    let rendered: Vec<String> = fields
                        .iter()
                        .zip(fvals)
                        .map(|((fname, _), val)| format!("{fname}: {val}"))
                        .collect();
                    NonExhaustive(join_witness(
                        format!("{struct_name} {{ {} }}", rendered.join(", ")),
                        tail,
                    ))
                }
                other => other,
            }
        }
        Type::List(elem_ty) => {
            let empty_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty, is_top_level)
                        || matches!(r[0], PatCell::Pat(MatchPattern::EmptyList(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            let cons_sub: Vec<_> = rows
                .iter()
                .filter_map(|r| {
                    if is_wild_for(r[0], ty, is_top_level) {
                        let mut next = Vec::with_capacity(2 + r.len() - 1);
                        next.push(PatCell::Wild);
                        next.push(PatCell::Wild);
                        next.extend_from_slice(&r[1..]);
                        Some(next)
                    } else if let PatCell::Pat(MatchPattern::ConsList { head, tail, .. }) = r[0] {
                        let mut next = Vec::with_capacity(2 + r.len() - 1);
                        next.push(PatCell::Pat(head));
                        next.push(PatCell::Pat(tail));
                        next.extend_from_slice(&r[1..]);
                        Some(next)
                    } else {
                        None
                    }
                })
                .collect();
            let mut cons_types = Vec::with_capacity(2 + rest_types.len());
            cons_types.push((elem_ty.as_ref().clone(), false));
            cons_types.push((ty.clone(), false));
            cons_types.extend_from_slice(rest_types);
            let empty_cov = wrap_witness(
                matrix_coverage(&empty_sub, rest_types, ctx, depth + 1, budget),
                "[]".to_string(),
            );
            let cons_cov = match matrix_coverage(&cons_sub, &cons_types, ctx, depth + 1, budget) {
                NonExhaustive(w) => {
                    let (parts, tail) = split_witness(w, 2);
                    NonExhaustive(join_witness(
                        format!("[{}, ..{}]", parts[0], parts[1]),
                        tail,
                    ))
                }
                other => other,
            };
            combine_coverage(empty_cov, cons_cov)
        }
        Type::EmptyList => {
            let empty_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty, is_top_level)
                        || matches!(r[0], PatCell::Pat(MatchPattern::EmptyList(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            wrap_witness(
                matrix_coverage(&empty_sub, rest_types, ctx, depth + 1, budget),
                "[]".to_string(),
            )
        }
        Type::Optional(_) => {
            let null_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty, is_top_level)
                        || matches!(r[0], PatCell::Pat(MatchPattern::Null(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            let non_null_sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty, is_top_level)
                        || matches!(r[0], PatCell::Pat(MatchPattern::Binding(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            combine_coverage(
                wrap_witness(
                    matrix_coverage(&null_sub, rest_types, ctx, depth + 1, budget),
                    "null".to_string(),
                ),
                wrap_witness(
                    matrix_coverage(&non_null_sub, rest_types, ctx, depth + 1, budget),
                    "_".to_string(),
                ),
            )
        }
        Type::Enum(_) | Type::Reply(_) | Type::Submit(_) | Type::ExitReason => {
            let Some(variants) = variant_schemas(ty, ctx.enums) else {
                return NonExhaustive(Some("_".to_string()));
            };
            let prefix = enum_prefix(ty);
            let mut coverage = Exhaustive;
            for (vname, field_tys, named_fields) in variants {
                let sub: Vec<_> = rows
                    .iter()
                    .filter_map(|r| {
                        specialize_enum_row(
                            r,
                            ty,
                            is_top_level,
                            vname,
                            field_tys.len(),
                            named_fields.as_deref(),
                        )
                    })
                    .collect();
                let mut sub_types = Vec::with_capacity(field_tys.len() + rest_types.len());
                sub_types.extend(field_tys.iter().cloned().map(|t| (t, false)));
                sub_types.extend_from_slice(rest_types);
                let next = match matrix_coverage(&sub, &sub_types, ctx, depth + 1, budget) {
                    NonExhaustive(w) => {
                        let (fvals, tail) = split_witness(w, field_tys.len());
                        let head = if field_tys.is_empty() {
                            format!("{prefix}::{vname}")
                        } else if let Some(names) = named_fields {
                            let rendered: Vec<String> = names
                                .iter()
                                .zip(fvals)
                                .map(|(n, v)| format!("{n}: {v}"))
                                .collect();
                            format!("{prefix}::{vname}({})", rendered.join(", "))
                        } else {
                            format!("{prefix}::{vname}({})", fvals.join(", "))
                        };
                        NonExhaustive(join_witness(head, tail))
                    }
                    other => other,
                };
                coverage = combine_coverage(coverage, next);
                if matches!(coverage, NonExhaustive(_)) {
                    break;
                }
            }
            coverage
        }
        Type::Null => {
            let sub: Vec<_> = rows
                .iter()
                .filter(|r| {
                    is_wild_for(r[0], ty, is_top_level)
                        || matches!(r[0], PatCell::Pat(MatchPattern::Null(_)))
                })
                .map(|r| r[1..].to_vec())
                .collect();
            wrap_witness(
                matrix_coverage(&sub, rest_types, ctx, depth + 1, budget),
                "null".to_string(),
            )
        }
        _ => {
            let sub: Vec<_> = rows
                .iter()
                .filter(|r| is_wild_for(r[0], ty, is_top_level))
                .map(|r| r[1..].to_vec())
                .collect();
            wrap_witness(
                matrix_coverage(&sub, rest_types, ctx, depth + 1, budget),
                "_".to_string(),
            )
        }
    }
}

pub(super) fn patterns_coverage(
    patterns: &[&MatchPattern],
    scrutinee_ty: &Type,
    enums: &EnumMap,
    structs: &StructMap,
    const_values: &HashMap<String, ConstValue>,
) -> PatternCoverage {
    let rows: Vec<Vec<PatCell<'_>>> = patterns.iter().map(|&p| vec![PatCell::Pat(p)]).collect();
    let ctx = CoverageCtx {
        enums,
        structs,
        const_values,
    };
    let mut budget = MAX_EXPANSION_BUDGET;
    matrix_coverage(&rows, &[(scrutinee_ty.clone(), true)], &ctx, 0, &mut budget)
}

/// Returns the first exhaustive-prefix length when at least one trailing arm
/// is unreachable. Coverage is monotonic as rows are added, so binary search
/// avoids re-running the matrix for every arm in an ordinary exhaustive match.
pub(super) fn unreachable_after_prefix(
    patterns: &[&MatchPattern],
    scrutinee_ty: &Type,
    enums: &EnumMap,
    structs: &StructMap,
    const_values: &HashMap<String, ConstValue>,
) -> Option<usize> {
    let mut low = 0;
    let mut high = patterns.len();
    while low < high {
        let middle = low + (high - low) / 2;
        if patterns_coverage(
            &patterns[..middle],
            scrutinee_ty,
            enums,
            structs,
            const_values,
        ) == Exhaustive
        {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    (low < patterns.len()).then_some(low)
}

#[cfg(test)]
mod tests {
    use crate::analyze;

    #[test]
    fn explicit_null_arm_exhausts_null_scrutinee() {
        let src = r#"
actor NullTest {
  on f -> int {
    match null {
      null => 0,
    }
  }
}
"#;
        let analysis = analyze(src);
        assert!(
            analysis.diagnostics.is_empty(),
            "explicit null arm must exhaust a null scrutinee: {:?}",
            analysis.diagnostics
        );

        let trailing = r#"
fn g -> int {
  match null {
    null => 0,
    null => 1,
  }
}
"#;
        let analysis = analyze(trailing);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "T005" && d.message.contains("unreachable")),
            "duplicate null arm must be unreachable: {:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn deeply_nested_and_multi_payload_exhaustive_matches_are_accepted() {
        let src = r#"
enum C { X, Y }
enum B { W(C), Z }
enum A { T(B), U }
enum Outer2 { Wrap2(int, C), None }

actor MatchTest {
  state v = 0

  on check_deep(a: A) -> int {
    match a {
      A::T(B::W(C::X)) => 1,
      A::T(B::W(C::Y)) => 2,
      A::T(B::Z) => 3,
      A::U => 4,
    }
  }

  on check_multi(o: Outer2) -> int {
    match o {
      Outer2::Wrap2(n, C::X) => n + 1,
      Outer2::Wrap2(n, C::Y) => n + 2,
      Outer2::None => 0,
    }
  }
}
"#;
        let analysis = analyze(src);
        assert!(
            analysis.diagnostics.is_empty(),
            "unexpected diagnostics: {:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn deep_match_budget_unknown_does_not_hide_a_definitely_empty_variant() {
        const DEPTH: usize = 32;

        fn deep_source(last_variants: &str) -> String {
            let mut src = String::new();
            src.push_str(&format!("enum E{} {{ {last_variants} }}\n", DEPTH - 1));
            for idx in (0..DEPTH - 1).rev() {
                src.push_str(&format!("enum E{idx} {{ Wrap(E{}, int) }}\n", idx + 1));
            }
            src.push_str("fn check(v: E0) -> int { match v { ");
            for idx in 0..DEPTH - 1 {
                src.push_str(&format!("E{idx}::Wrap("));
            }
            src.push_str(&format!("E{}::End", DEPTH - 1));
            for _ in 0..DEPTH - 1 {
                src.push_str(", _)");
            }
            src.push_str(" => 1, } }");
            src
        }

        let exhaustive = analyze(&deep_source("End"));
        assert!(
            exhaustive.diagnostics.is_empty(),
            "deep exhaustive match was rejected: {:?}",
            exhaustive.diagnostics
        );

        let missing = analyze(&deep_source("End, Missing"));
        assert!(
            missing
                .diagnostics
                .iter()
                .any(|d| d.code == "T005" && d.message.contains("non-exhaustive")),
            "empty deep variant must remain definitely missing: {:?}",
            missing.diagnostics
        );
    }

    #[test]
    fn missing_deep_or_multi_payload_branch_is_still_rejected() {
        let src = r#"
enum C { X, Y }
enum B { W(C), Z }
enum A { T(B), U }

actor MatchTest {
  state v = 0

  on check_missing(a: A) -> int {
    match a {
      A::T(B::W(C::X)) => 1,
      A::T(B::Z) => 3,
      A::U => 4,
    }
  }
}
"#;
        let analysis = analyze(src);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|d| d.code == "T005" && d.message.contains("non-exhaustive")),
            "expected non-exhaustive diagnostic, got: {:?}",
            analysis.diagnostics
        );
    }

    #[test]
    fn nested_duplicates_and_trailing_arms_after_full_coverage_are_unreachable() {
        let src = r#"
enum E { A(int), B }

fn duplicate(v: E) -> int {
  match v {
    E::A(1) => 1,
    E::A(1) => 2,
    _ => 0,
  }
}

fn trailing(v: E) -> int {
  match v {
    E::A(1) => 1,
    E::A(n) => n,
    E::B => 0,
    E::A(2) => 3,
  }
}
"#;
        let analysis = analyze(src);
        let unreachable: Vec<_> = analysis
            .diagnostics
            .iter()
            .filter(|diagnostic| {
                diagnostic.code == "T005" && diagnostic.message.contains("unreachable")
            })
            .collect();
        assert_eq!(
            unreachable.len(),
            2,
            "expected one diagnostic in each match: {:?}",
            analysis.diagnostics
        );
    }
}
