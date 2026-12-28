use crate::lower::control::assigned::collect_pattern_bindings;
use crate::lower::*;

pub(crate) fn pattern_has_bindings(pattern: &MatchPattern) -> bool {
    let mut set = BTreeSet::new();
    collect_pattern_bindings(pattern, &mut set);
    !set.is_empty()
}

pub(crate) fn expand_or_with_bindings(pattern: &MatchPattern) -> Vec<MatchPattern> {
    match pattern {
        MatchPattern::Or { patterns, .. } if pattern_has_bindings(pattern) => {
            patterns.iter().flat_map(expand_or_with_bindings).collect()
        }
        MatchPattern::ConsList { head, tail, span } => {
            let heads = expand_or_with_bindings(head);
            let tails = expand_or_with_bindings(tail);
            if heads.len() == 1 && tails.len() == 1 {
                return vec![pattern.clone()];
            }
            let mut out = Vec::with_capacity(heads.len() * tails.len());
            for h in &heads {
                for t in &tails {
                    out.push(MatchPattern::ConsList {
                        head: Box::new(h.clone()),
                        tail: Box::new(t.clone()),
                        span: *span,
                    });
                }
            }
            out
        }
        MatchPattern::Tuple { elements, span } => {
            let expanded_subs: Vec<Vec<MatchPattern>> =
                elements.iter().map(expand_or_with_bindings).collect();
            if expanded_subs.iter().all(|v| v.len() == 1) {
                return vec![pattern.clone()];
            }
            let mut combos: Vec<Vec<MatchPattern>> = vec![Vec::new()];
            for sub_alts in expanded_subs {
                let mut next = Vec::new();
                for prefix in &combos {
                    for alt in &sub_alts {
                        let mut row = prefix.clone();
                        row.push(alt.clone());
                        next.push(row);
                    }
                }
                combos = next;
            }
            combos
                .into_iter()
                .map(|elements| MatchPattern::Tuple {
                    elements,
                    span: *span,
                })
                .collect()
        }
        MatchPattern::Struct { name, fields, span } => {
            let expanded_subs: Vec<(&Name, Vec<MatchPattern>)> = fields
                .iter()
                .map(|(n, p)| (n, expand_or_with_bindings(p)))
                .collect();
            if expanded_subs.iter().all(|(_, v)| v.len() == 1) {
                return vec![pattern.clone()];
            }
            let mut combos: Vec<Vec<(Name, MatchPattern)>> = vec![Vec::new()];
            for (fname, sub_alts) in expanded_subs {
                let mut next = Vec::new();
                for prefix in &combos {
                    for alt in &sub_alts {
                        let mut row = prefix.clone();
                        row.push((fname.clone(), alt.clone()));
                        next.push(row);
                    }
                }
                combos = next;
            }
            combos
                .into_iter()
                .map(|fields| MatchPattern::Struct {
                    name: name.clone(),
                    fields,
                    span: *span,
                })
                .collect()
        }
        MatchPattern::EnumVariant {
            enum_name,
            variant,
            args,
            span,
        } => match args {
            wings_syntax::ast::EnumPatternArgs::Unit => vec![pattern.clone()],
            wings_syntax::ast::EnumPatternArgs::Tuple(subpats) => {
                let expanded_subs: Vec<Vec<MatchPattern>> =
                    subpats.iter().map(expand_or_with_bindings).collect();
                if expanded_subs.iter().all(|v| v.len() == 1) {
                    return vec![pattern.clone()];
                }
                let mut combos: Vec<Vec<MatchPattern>> = vec![Vec::new()];
                for sub_alts in expanded_subs {
                    let mut next = Vec::new();
                    for prefix in &combos {
                        for alt in &sub_alts {
                            let mut row = prefix.clone();
                            row.push(alt.clone());
                            next.push(row);
                        }
                    }
                    combos = next;
                }
                combos
                    .into_iter()
                    .map(|tuple_pats| MatchPattern::EnumVariant {
                        enum_name: enum_name.clone(),
                        variant: variant.clone(),
                        args: wings_syntax::ast::EnumPatternArgs::Tuple(tuple_pats),
                        span: *span,
                    })
                    .collect()
            }
            wings_syntax::ast::EnumPatternArgs::Named(fields) => {
                let expanded_subs: Vec<(&Name, Vec<MatchPattern>)> = fields
                    .iter()
                    .map(|(n, p)| (n, expand_or_with_bindings(p)))
                    .collect();
                if expanded_subs.iter().all(|(_, v)| v.len() == 1) {
                    return vec![pattern.clone()];
                }
                let mut combos: Vec<Vec<(Name, MatchPattern)>> = vec![Vec::new()];
                for (name, sub_alts) in expanded_subs {
                    let mut next = Vec::new();
                    for prefix in &combos {
                        for alt in &sub_alts {
                            let mut row = prefix.clone();
                            row.push((name.clone(), alt.clone()));
                            next.push(row);
                        }
                    }
                    combos = next;
                }
                combos
                    .into_iter()
                    .map(|named_pats| MatchPattern::EnumVariant {
                        enum_name: enum_name.clone(),
                        variant: variant.clone(),
                        args: wings_syntax::ast::EnumPatternArgs::Named(named_pats),
                        span: *span,
                    })
                    .collect()
            }
        },
        _ => vec![pattern.clone()],
    }
}

impl Lowerer<'_> {
    fn resolve_int_bound_val(
        &self,
        bound: &wings_syntax::ast::IntPatternBound,
    ) -> Result<i64, String> {
        match bound {
            wings_syntax::ast::IntPatternBound::Literal(v, _) => Ok(*v),
            wings_syntax::ast::IntPatternBound::Const(name) => match self
                .const_values
                .and_then(|map| map.get(&name.text))
                .copied()
            {
                Some(wings_sema::ConstValue::Int(v)) => Ok(v),
                _ => Err(format!(
                    "unknown int const '{}' in range pattern",
                    name.text
                )),
            },
        }
    }

    pub(crate) fn lower_int_range_test(
        &mut self,
        scrutinee: Register,
        start: Option<&wings_syntax::ast::IntPatternBound>,
        end: Option<&wings_syntax::ast::IntPatternBound>,
        inclusive: bool,
    ) -> Result<Register, String> {
        let lo = start.map(|b| self.resolve_int_bound_val(b)).transpose()?;
        let hi = end.map(|b| self.resolve_int_bound_val(b)).transpose()?;
        let hi_cmp = if inclusive {
            Comparison::LessEqual
        } else {
            Comparison::Less
        };
        match (lo, hi) {
            (Some(lo_v), Some(hi_v)) => {
                let lo_reg = self.push(ValueType::Int, Operation::Constant(lo_v))?;
                let lo_ok = self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::GreaterEqual, scrutinee, lo_reg),
                )?;
                self.lower_branch_with(
                    lo_ok,
                    &[],
                    |this| {
                        let hi_reg = this.push(ValueType::Int, Operation::Constant(hi_v))?;
                        this.push(
                            ValueType::Bool,
                            Operation::Compare(hi_cmp, scrutinee, hi_reg),
                        )
                    },
                    |this| this.push(ValueType::Bool, Operation::Constant(0)),
                )
            }
            (Some(lo_v), None) => {
                let lo_reg = self.push(ValueType::Int, Operation::Constant(lo_v))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::GreaterEqual, scrutinee, lo_reg),
                )
            }
            (None, Some(hi_v)) => {
                let hi_reg = self.push(ValueType::Int, Operation::Constant(hi_v))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(hi_cmp, scrutinee, hi_reg),
                )
            }
            (None, None) => self.push(ValueType::Bool, Operation::Constant(1)),
        }
    }

    pub(crate) fn enum_pattern_fields<'p>(
        &self,
        scrutinee: Register,
        enum_name: &str,
        variant: &str,
        args: &'p wings_syntax::ast::EnumPatternArgs,
    ) -> Result<Vec<(usize, ValueType, &'p MatchPattern)>, String> {
        if matches!(enum_name, "ExitReason" | "Reply" | "Submit") {
            let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                return Err("expected builtin enum record".into());
            };
            let mut out = Vec::new();
            if let wings_syntax::ast::EnumPatternArgs::Tuple(subpats) = args
                && let Some(subpat) = subpats.first()
            {
                let field_idx = match (enum_name, variant) {
                    ("ExitReason", "Fault") | ("Reply", "Ok") | ("Submit", "Ok") => 1,
                    ("Reply", "Failed") => 2,
                    _ => return Err("unexpected binding on unit builtin variant".into()),
                };
                let field_ty = self.schemas.records[usize::from(schema_idx)].fields[field_idx].1;
                out.push((field_idx, field_ty, subpat));
            }
            return Ok(out);
        }

        let variant_fields = {
            let layout = self.enum_layout(enum_name)?;
            layout
                .variants
                .iter()
                .find(|v| v.name == variant)
                .ok_or("unknown enum variant in match")?
                .fields
                .clone()
        };
        let mut out = Vec::new();
        match args {
            wings_syntax::ast::EnumPatternArgs::Unit => {}
            wings_syntax::ast::EnumPatternArgs::Tuple(subpats) => {
                for (subpat, (_, slot, vty)) in subpats.iter().zip(&variant_fields) {
                    out.push((*slot, *vty, subpat));
                }
            }
            wings_syntax::ast::EnumPatternArgs::Named(field_pats) => {
                for (field, subpat) in field_pats {
                    let (_, slot, vty) = variant_fields
                        .iter()
                        .find(|(opt_name, _, _)| opt_name.as_deref() == Some(field.text.as_str()))
                        .ok_or("unknown enum field in match")?;
                    out.push((*slot, *vty, subpat));
                }
            }
        }
        Ok(out)
    }
}
