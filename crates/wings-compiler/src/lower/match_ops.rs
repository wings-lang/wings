pub(super) use super::match_expand::{expand_or_with_bindings, pattern_has_bindings};
use super::*;

impl Lowerer<'_> {
    pub(super) fn lower_match_arms(
        &mut self,
        scrutinee: Register,
        arms: &[MatchArm],
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let mut mutated = BTreeSet::new();
        for arm in arms {
            collect_assigned_arm(arm, &mut mutated);
        }
        let mutated_keys: Vec<String> = mutated
            .into_iter()
            .filter(|key| self.bindings.contains_key(key))
            .collect();
        let mut expanded_arms: Vec<(MatchPattern, Option<&Expr>, &Block)> = Vec::new();
        for arm in arms {
            for pat in expand_or_with_bindings(&arm.pattern) {
                expanded_arms.push((pat, arm.guard.as_ref(), &arm.body));
            }
        }
        self.lower_match_chain(scrutinee, &expanded_arms, &mutated_keys, expected_opt)
    }

    fn lower_match_chain(
        &mut self,
        scrutinee: Register,
        arms: &[(MatchPattern, Option<&Expr>, &Block)],
        mutated_keys: &[String],
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let [(pat, guard, body), rest @ ..] = arms else {
            return Err("empty match arms".into());
        };
        if guard.is_none() && (rest.is_empty() || matches!(pat, MatchPattern::Wildcard(_))) {
            return self.lower_match_arm_body(scrutinee, pat, body, expected_opt);
        }

        let cond = self.lower_pattern_test(scrutinee, pat, true)?;

        self.lower_branch_with(
            cond,
            mutated_keys,
            |this| {
                if let Some(guard_expr) = guard {
                    let mut saved: Vec<(String, Option<Register>)> = Vec::new();
                    this.bind_pattern(scrutinee, pat, true, &mut saved)?;
                    let guard_cond = this.expression(guard_expr)?;
                    let res = this.lower_branch_with(
                        guard_cond,
                        mutated_keys,
                        |inner| {
                            let val = inner.block(body)?;
                            if let Some(target_ty) = expected_opt {
                                inner.coerce_value(val, target_ty)
                            } else {
                                Ok(val)
                            }
                        },
                        |inner| {
                            for (name, prev) in saved.iter().rev() {
                                if let Some(reg) = prev {
                                    inner.bindings.insert(name.clone(), *reg);
                                } else {
                                    inner.bindings.remove(name);
                                }
                            }
                            inner.lower_match_chain(scrutinee, rest, mutated_keys, expected_opt)
                        },
                    )?;
                    for (name, prev) in saved.into_iter().rev() {
                        if let Some(reg) = prev {
                            this.bindings.insert(name, reg);
                        } else {
                            this.bindings.remove(&name);
                        }
                    }
                    Ok(res)
                } else {
                    this.lower_match_arm_body(scrutinee, pat, body, expected_opt)
                }
            },
            |this| this.lower_match_chain(scrutinee, rest, mutated_keys, expected_opt),
        )
    }

    fn enum_pattern_fields<'p>(
        &self,
        scrutinee: Register,
        enum_name: &str,
        variant: &str,
        args: &'p wings_syntax::ast::EnumPatternArgs,
    ) -> Result<Vec<(usize, ValueType, &'p MatchPattern)>, String> {
        if matches!(enum_name, "ExitReason" | "Reply") {
            let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                return Err("expected builtin enum record".into());
            };
            let mut out = Vec::new();
            if let wings_syntax::ast::EnumPatternArgs::Tuple(subpats) = args {
                if let Some(subpat) = subpats.first() {
                    let field_idx = match (enum_name, variant) {
                        ("ExitReason", "Fault") | ("Reply", "Ok") => 1,
                        ("Reply", "Failed") => 2,
                        _ => return Err("unexpected binding on unit builtin variant".into()),
                    };
                    let field_ty = self.records[usize::from(schema_idx)].fields[field_idx].1;
                    out.push((field_idx, field_ty, subpat));
                }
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

    pub(super) fn lower_pattern_test(
        &mut self,
        scrutinee: Register,
        pattern: &MatchPattern,
        is_top_level: bool,
    ) -> Result<Register, String> {
        match pattern {
            MatchPattern::Wildcard(_) => self.push(ValueType::Bool, Operation::Constant(1)),
            MatchPattern::Bytes(parts, _) => self.test_bytes(scrutinee, parts),
            MatchPattern::Binding(_) => {
                // A top-level binding pattern is a non-null presence test for
                // nullable scrutinees (T?); for every other type it is
                // irrefutable, so the test constant-folds to true.
                let ty = self.instructions[scrutinee].ty;
                let nullable = matches!(ty, ValueType::Pid | ValueType::RequestId)
                    || self.null_regs.contains(&scrutinee)
                    || self.opt_inner_type(ty).is_some();
                if is_top_level && nullable {
                    self.lower_opt_is_present(scrutinee)
                } else {
                    self.push(ValueType::Bool, Operation::Constant(1))
                }
            }
            MatchPattern::Const(name) => {
                let val = self
                    .const_values
                    .and_then(|map| map.get(&name.text))
                    .copied()
                    .ok_or_else(|| format!("unknown const '{}' in pattern", name.text))?;
                match val {
                    wings_sema::ConstValue::Int(v) => {
                        let target = self.push(ValueType::Int, Operation::Constant(v))?;
                        self.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, scrutinee, target),
                        )
                    }
                    wings_sema::ConstValue::Bool(b) => {
                        let target =
                            self.push(ValueType::Bool, Operation::Constant(i64::from(b)))?;
                        self.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, scrutinee, target),
                        )
                    }
                    wings_sema::ConstValue::Float(_) => {
                        Err("float consts are not supported in match patterns".into())
                    }
                }
            }
            MatchPattern::Null(_) => self.lower_opt_is_null(scrutinee),
            MatchPattern::Integer(val, _) => {
                let target = self.push(ValueType::Int, Operation::Constant(*val))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, scrutinee, target),
                )
            }
            MatchPattern::IntRange {
                start,
                end,
                inclusive,
                ..
            } => self.lower_int_range_test(scrutinee, start.as_ref(), end.as_ref(), *inclusive),
            MatchPattern::Tuple { elements, .. } => {
                let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                    return Err("expected tuple record in match".into());
                };
                let schema_fields = self.records[usize::from(schema_idx)].fields.clone();
                let subs: Vec<(usize, ValueType, &MatchPattern)> = elements
                    .iter()
                    .enumerate()
                    .filter(|(_, p)| {
                        !matches!(p, MatchPattern::Wildcard(_) | MatchPattern::Binding(_))
                    })
                    .map(|(i, p)| (i, schema_fields[i].1, p))
                    .collect();
                if subs.is_empty() {
                    return self.push(ValueType::Bool, Operation::Constant(1));
                }
                self.lower_subpattern_chain(scrutinee, &subs)
            }
            MatchPattern::Struct { fields, .. } => {
                let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                    return Err("expected struct record in match".into());
                };
                let schema_fields = self.records[usize::from(schema_idx)].fields.clone();
                let mut subs = Vec::new();
                for (fname, subpat) in fields {
                    if matches!(subpat, MatchPattern::Wildcard(_) | MatchPattern::Binding(_)) {
                        continue;
                    }
                    let (slot, (_, vty)) = schema_fields
                        .iter()
                        .enumerate()
                        .find(|(_, (n, _))| n == &fname.text)
                        .ok_or("unknown struct field in match")?;
                    subs.push((slot, *vty, subpat));
                }
                if subs.is_empty() {
                    return self.push(ValueType::Bool, Operation::Constant(1));
                }
                self.lower_subpattern_chain(scrutinee, &subs)
            }
            MatchPattern::Boolean(val, _) => {
                let target = self.push(ValueType::Bool, Operation::Constant(i64::from(*val)))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, scrutinee, target),
                )
            }
            MatchPattern::String(lit, _) => {
                let target =
                    self.push(ValueType::StringRef, Operation::StringLiteral(lit.clone()))?;
                self.push(ValueType::Bool, Operation::EqualStrings(scrutinee, target))
            }
            MatchPattern::EmptyList(_) => {
                self.push(ValueType::Bool, Operation::IsEmptyInts(scrutinee))
            }
            MatchPattern::ConsList { head, tail, span } => {
                let empty = self.push(ValueType::Bool, Operation::IsEmptyInts(scrutinee))?;
                let zero = self.push(ValueType::Bool, Operation::Constant(0))?;
                let non_empty = self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, empty, zero),
                )?;
                let head_refutable = !matches!(
                    head.as_ref(),
                    MatchPattern::Wildcard(_) | MatchPattern::Binding(_)
                );
                let tail_refutable = !matches!(
                    tail.as_ref(),
                    MatchPattern::Wildcard(_) | MatchPattern::Binding(_)
                );
                if !head_refutable && !tail_refutable {
                    return Ok(non_empty);
                }
                let elem_vty = self.resolve_list_elem_span(*span)?;
                let is_ref = elem_vty.is_reference();
                self.lower_branch_with(
                    non_empty,
                    &[],
                    |this| {
                        if head_refutable && tail_refutable {
                            let h = this.push(
                                elem_vty,
                                if is_ref {
                                    Operation::HeadRef(scrutinee)
                                } else {
                                    Operation::HeadInt(scrutinee)
                                },
                            )?;
                            let h_ok = this.lower_pattern_test(h, head, false)?;
                            this.lower_branch_with(
                                h_ok,
                                &[],
                                |inner| {
                                    let list_ty = inner.instructions[scrutinee].ty;
                                    let t = inner.push(
                                        list_ty,
                                        if is_ref {
                                            Operation::TailRefs(scrutinee)
                                        } else {
                                            Operation::TailInts(scrutinee)
                                        },
                                    )?;
                                    inner.lower_pattern_test(t, tail, false)
                                },
                                |inner| inner.push(ValueType::Bool, Operation::Constant(0)),
                            )
                        } else if head_refutable {
                            let h = this.push(
                                elem_vty,
                                if is_ref {
                                    Operation::HeadRef(scrutinee)
                                } else {
                                    Operation::HeadInt(scrutinee)
                                },
                            )?;
                            this.lower_pattern_test(h, head, false)
                        } else {
                            let list_ty = this.instructions[scrutinee].ty;
                            let t = this.push(
                                list_ty,
                                if is_ref {
                                    Operation::TailRefs(scrutinee)
                                } else {
                                    Operation::TailInts(scrutinee)
                                },
                            )?;
                            this.lower_pattern_test(t, tail, false)
                        }
                    },
                    |this| this.push(ValueType::Bool, Operation::Constant(0)),
                )
            }
            MatchPattern::Or { patterns, .. } => {
                self.lower_or_pattern_test(scrutinee, patterns, is_top_level)
            }
            MatchPattern::EnumVariant {
                enum_name,
                variant,
                args,
                ..
            } => {
                let tag_val = match enum_name.text.as_str() {
                    "ExitReason" => builtin_enums::exit_reason_tag(&variant.text)?,
                    "Reply" => builtin_enums::reply_tag(&variant.text)?,
                    _ => {
                        let layout = self.enum_layout(&enum_name.text)?;
                        layout
                            .variants
                            .iter()
                            .find(|v| v.name == variant.text)
                            .ok_or("unknown enum variant in match")?
                            .tag
                    }
                };
                let actual_tag = self.push(
                    ValueType::Int,
                    Operation::RecordField {
                        value: scrutinee,
                        field: 0,
                    },
                )?;
                let expected = self.push(ValueType::Int, Operation::Constant(tag_val))?;
                let tag_ok = self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, actual_tag, expected),
                )?;

                let refutable_subs: Vec<_> = self
                    .enum_pattern_fields(scrutinee, &enum_name.text, &variant.text, args)?
                    .into_iter()
                    .filter(|(_, _, p)| {
                        !matches!(p, MatchPattern::Wildcard(_) | MatchPattern::Binding(_))
                    })
                    .collect();

                if refutable_subs.is_empty() {
                    return Ok(tag_ok);
                }

                self.lower_branch_with(
                    tag_ok,
                    &[],
                    |this| this.lower_subpattern_chain(scrutinee, &refutable_subs),
                    |this| this.push(ValueType::Bool, Operation::Constant(0)),
                )
            }
        }
    }

    fn lower_or_pattern_test(
        &mut self,
        scrutinee: Register,
        patterns: &[MatchPattern],
        is_top_level: bool,
    ) -> Result<Register, String> {
        let [first, rest @ ..] = patterns else {
            return self.push(ValueType::Bool, Operation::Constant(0));
        };
        let cond = self.lower_pattern_test(scrutinee, first, is_top_level)?;
        if rest.is_empty() {
            return Ok(cond);
        }
        self.lower_branch_with(
            cond,
            &[],
            |this| this.push(ValueType::Bool, Operation::Constant(1)),
            |this| this.lower_or_pattern_test(scrutinee, rest, is_top_level),
        )
    }

    fn lower_subpattern_chain(
        &mut self,
        parent: Register,
        subs: &[(usize, ValueType, &MatchPattern)],
    ) -> Result<Register, String> {
        let [(slot, vty, pat), rest @ ..] = subs else {
            return self.push(ValueType::Bool, Operation::Constant(1));
        };
        let field_val = self.push(
            *vty,
            Operation::RecordField {
                value: parent,
                field: *slot,
            },
        )?;
        let cond = self.lower_pattern_test(field_val, pat, false)?;
        if rest.is_empty() {
            return Ok(cond);
        }
        self.lower_branch_with(
            cond,
            &[],
            |this| this.lower_subpattern_chain(parent, rest),
            |this| this.push(ValueType::Bool, Operation::Constant(0)),
        )
    }

    pub(super) fn lower_match_arm_body(
        &mut self,
        scrutinee: Register,
        pattern: &MatchPattern,
        body: &Block,
        expected_opt: Option<ValueType>,
    ) -> Result<Register, String> {
        let mut saved: Vec<(String, Option<Register>)> = Vec::new();
        self.bind_pattern(scrutinee, pattern, true, &mut saved)?;
        let res = self.block(body)?;
        for (name, prev) in saved.into_iter().rev() {
            if let Some(reg) = prev {
                self.bindings.insert(name, reg);
            } else {
                self.bindings.remove(&name);
            }
        }
        if let Some(target_ty) = expected_opt {
            self.coerce_value(res, target_ty)
        } else {
            Ok(res)
        }
    }

    pub(super) fn bind_pattern(
        &mut self,
        scrutinee: Register,
        pattern: &MatchPattern,
        is_top_level: bool,
        saved: &mut Vec<(String, Option<Register>)>,
    ) -> Result<(), String> {
        match pattern {
            MatchPattern::Wildcard(_)
            | MatchPattern::Const(_)
            | MatchPattern::Null(_)
            | MatchPattern::Integer(_, _)
            | MatchPattern::IntRange { .. }
            | MatchPattern::Boolean(_, _)
            | MatchPattern::String(_, _)
            | MatchPattern::EmptyList(_) => Ok(()),
            MatchPattern::Bytes(parts, _) => self.bind_bytes(scrutinee, parts, saved),
            MatchPattern::Binding(name) => {
                if name.text != "_" && !name.text.is_empty() {
                    let bound = if is_top_level {
                        self.lower_opt_unwrap(scrutinee)?
                    } else {
                        scrutinee
                    };
                    saved.push((name.text.clone(), self.bindings.get(&name.text).copied()));
                    self.bindings.insert(name.text.clone(), bound);
                }
                Ok(())
            }
            MatchPattern::ConsList { head, tail, span } => {
                let elem_vty = self.resolve_list_elem_span(*span)?;
                let is_ref = elem_vty.is_reference();
                if pattern_has_bindings(head) {
                    let h = self.push(
                        elem_vty,
                        if is_ref {
                            Operation::HeadRef(scrutinee)
                        } else {
                            Operation::HeadInt(scrutinee)
                        },
                    )?;
                    self.bind_pattern(h, head, false, saved)?;
                }
                if pattern_has_bindings(tail) {
                    let list_ty = self.instructions[scrutinee].ty;
                    let t = self.push(
                        list_ty,
                        if is_ref {
                            Operation::TailRefs(scrutinee)
                        } else {
                            Operation::TailInts(scrutinee)
                        },
                    )?;
                    self.bind_pattern(t, tail, false, saved)?;
                }
                Ok(())
            }
            MatchPattern::Or { .. } => Ok(()),
            MatchPattern::Tuple { elements, .. } => {
                let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                    return Err("expected tuple record in match".into());
                };
                let schema_fields = self.records[usize::from(schema_idx)].fields.clone();
                for (slot, subpat) in elements.iter().enumerate() {
                    if matches!(subpat, MatchPattern::Wildcard(_)) {
                        continue;
                    }
                    let extracted = self.push(
                        schema_fields[slot].1,
                        Operation::RecordField {
                            value: scrutinee,
                            field: slot,
                        },
                    )?;
                    self.bind_pattern(extracted, subpat, false, saved)?;
                }
                Ok(())
            }
            MatchPattern::Struct { fields, .. } => {
                let ValueType::RecordRef(schema_idx) = self.instructions[scrutinee].ty else {
                    return Err("expected struct record in match".into());
                };
                let schema_fields = self.records[usize::from(schema_idx)].fields.clone();
                for (fname, subpat) in fields {
                    if matches!(subpat, MatchPattern::Wildcard(_)) {
                        continue;
                    }
                    let (slot, (_, vty)) = schema_fields
                        .iter()
                        .enumerate()
                        .find(|(_, (n, _))| n == &fname.text)
                        .ok_or("unknown struct field in match")?;
                    let extracted = self.push(
                        *vty,
                        Operation::RecordField {
                            value: scrutinee,
                            field: slot,
                        },
                    )?;
                    self.bind_pattern(extracted, subpat, false, saved)?;
                }
                Ok(())
            }
            MatchPattern::EnumVariant {
                enum_name,
                variant,
                args,
                ..
            } => {
                let fields =
                    self.enum_pattern_fields(scrutinee, &enum_name.text, &variant.text, args)?;
                for (slot, vty, subpat) in fields {
                    if matches!(subpat, MatchPattern::Wildcard(_)) {
                        continue;
                    }
                    let extracted = self.push(
                        vty,
                        Operation::RecordField {
                            value: scrutinee,
                            field: slot,
                        },
                    )?;
                    self.bind_pattern(extracted, subpat, false, saved)?;
                }
                Ok(())
            }
        }
    }
}
