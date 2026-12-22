use super::exhaustiveness::{PatternCoverage, patterns_coverage, unreachable_after_prefix};
use super::exhaustiveness_int::{IntIntervalSet, pattern_int_interval};
use super::pattern_key::{pattern_case, pattern_key};
use super::*;

impl Checker {
    pub(super) fn bind_pattern_name(
        &mut self,
        binding: &Name,
        ty: Type,
        body_span: Span,
        seen_bindings: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) {
        if binding.text != "_" && !binding.text.is_empty() {
            if !is_snake_case(&binding.text) {
                let message = if is_pascal_case(&binding.text) {
                    "pattern bindings must use snake_case; qualify enum variants as 'Enum::Variant' or use UPPER_SNAKE_CASE for constants"
                } else {
                    "pattern bindings must use snake_case"
                };
                self.error("T020", message, binding.span);
            }
            if !seen_bindings.insert(binding.text.clone()) {
                self.error("T004", "duplicate pattern binding", binding.span);
            } else {
                arm_scope.remove(&binding.text);
                self.bind(binding, SymbolKind::Local, ty, body_span, arm_scope);
            }
        }
    }

    pub(super) fn check_match(
        &mut self,
        scrutinee: &Expr,
        arms: &[MatchArm],
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let scrutinee_ty = self.expression(scrutinee, scope);
        if !matches!(
            scrutinee_ty,
            Type::Int
                | Type::Float
                | Type::Bool
                | Type::String
                | Type::Opaque(_, _)
                | Type::Bytes
                | Type::List(_)
                | Type::EmptyList
                | Type::Tuple(_)
                | Type::Struct(_)
                | Type::Enum(_)
                | Type::ExitReason
                | Type::Reply(_)
                | Type::Optional(_)
                | Type::Null
                | Type::Pid
                | Type::ActorPid(_)
                | Type::Unknown
        ) {
            self.error(
                "T005",
                format!(
                    "match supports int, float, bool, str, bytes, [T], tuple, struct, enum, optional and pid, found {scrutinee_ty}"
                ),
                scrutinee.span,
            );
        }
        if arms.is_empty() {
            self.error("T005", "match requires at least one arm", span);
            return Type::Unknown;
        }
        let mut expected_result: Option<Type> = None;
        let mut cases = HashSet::new();
        let mut nested_patterns = HashSet::new();
        // Guarded arms do not count toward unconditional coverage.
        let unguarded_patterns: Vec<(usize, &MatchPattern)> = arms
            .iter()
            .enumerate()
            .filter(|(_, arm)| arm.guard.is_none())
            .map(|(idx, arm)| (idx, &arm.pattern))
            .collect();
        let unguarded_refs: Vec<&MatchPattern> =
            unguarded_patterns.iter().map(|(_, p)| *p).collect();
        let coverage = patterns_coverage(
            &unguarded_refs,
            &scrutinee_ty,
            &self.enums,
            &self.structs,
            &self.const_values,
        );
        let exhaustive_at_arm = if coverage == PatternCoverage::Exhaustive {
            unreachable_after_prefix(
                &unguarded_refs,
                &scrutinee_ty,
                &self.enums,
                &self.structs,
                &self.const_values,
            )
            .map(|prefix_len| unguarded_patterns[prefix_len - 1].0)
        } else {
            None
        };
        let mut int_intervals = IntIntervalSet::default();

        for (arm_index, arm) in arms.iter().enumerate() {
            let already_exhaustive = exhaustive_at_arm.is_some_and(|last| arm_index > last);
            let int_covered = if scrutinee_ty == Type::Int {
                if let Some((lo, hi)) = pattern_int_interval(&arm.pattern, &self.const_values) {
                    let covered = int_intervals.contains(lo, hi);
                    if arm.guard.is_none() {
                        int_intervals.insert(lo, hi);
                    }
                    covered
                } else {
                    false
                }
            } else {
                false
            };
            let duplicate = if arm.guard.is_none() {
                match pattern_case(&arm.pattern, &scrutinee_ty, &self.const_values) {
                    Some(case) => !cases.insert(case),
                    None => !nested_patterns.insert(pattern_key(&arm.pattern, &self.const_values)),
                }
            } else {
                match pattern_case(&arm.pattern, &scrutinee_ty, &self.const_values) {
                    Some(case) => cases.contains(&case),
                    None => {
                        nested_patterns.contains(&pattern_key(&arm.pattern, &self.const_values))
                    }
                }
            };
            if already_exhaustive || duplicate || int_covered {
                self.error(
                    "T005",
                    "unreachable match arm: pattern already covered",
                    arm.span,
                );
            }
            let mut arm_scope = scope.clone();
            let mut seen_bindings = HashSet::new();
            self.check_pattern(
                &arm.pattern,
                &scrutinee_ty,
                arm.body.span,
                true,
                &mut seen_bindings,
                &mut arm_scope,
            );
            if let Some(guard) = &arm.guard {
                let prev_effects = self.effects_allowed;
                let prev_guard = self.in_guard;
                self.effects_allowed = false;
                self.in_guard = true;
                let guard_ty = self.expression(guard, &arm_scope);
                self.require(&guard_ty, &Type::Bool, guard.span);
                self.effects_allowed = prev_effects;
                self.in_guard = prev_guard;
            }
            let arm_ty = self.block(&arm.body, &mut arm_scope);
            if let Some(expected) = &mut expected_result {
                *expected = self.join_branch_types(expected, &arm_ty, arm.body.span);
            } else {
                expected_result = Some(arm_ty);
            }
        }

        if scrutinee_ty != Type::Unknown {
            match coverage {
                PatternCoverage::NonExhaustive(witness) => {
                    let msg = match witness.as_deref() {
                        Some(w) if !w.is_empty() && w != "_" => format!(
                            "non-exhaustive match; missing case '{w}' (add missing cases or a '_' fallback arm)"
                        ),
                        _ => "non-exhaustive match; add missing cases or a '_' fallback arm"
                            .to_string(),
                    };
                    self.error("T005", msg, span);
                }
                PatternCoverage::Unknown => {
                    self.error(
                        "T021",
                        "match exhaustiveness analysis exceeded complexity limit",
                        span,
                    );
                }
                PatternCoverage::Exhaustive => {}
            }
        }
        expected_result.unwrap_or(Type::Unknown)
    }

    pub(super) fn check_pattern(
        &mut self,
        pattern: &MatchPattern,
        scrutinee_ty: &Type,
        body_span: Span,
        is_top_level: bool,
        seen_bindings: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) {
        match pattern {
            MatchPattern::Wildcard(_) => {}
            MatchPattern::Bytes(parts, span) => {
                self.check_byte_pattern(
                    parts,
                    *span,
                    scrutinee_ty,
                    body_span,
                    seen_bindings,
                    arm_scope,
                );
            }
            MatchPattern::Const(name) => {
                if let Some(&sym) = self
                    .const_symbols
                    .get(&name.text)
                    .filter(|_| self.type_name_visible(&name.text))
                {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: name.span,
                        symbol: sym,
                    });
                    match self.const_values.get(&name.text) {
                        Some(ConstValue::Int(_)) => {
                            self.require(&Type::Int, scrutinee_ty, name.span);
                        }
                        Some(ConstValue::Bool(_)) => {
                            self.require(&Type::Bool, scrutinee_ty, name.span);
                        }
                        Some(ConstValue::Float(_)) => {
                            self.error(
                                "T005",
                                "float constants are not supported in match patterns; use a guard",
                                name.span,
                            );
                        }
                        Some(ConstValue::Duration(_)) | Some(ConstValue::Size(_)) => {
                            self.error(
                                "T005",
                                "duration and size constants are not supported in match patterns; use a guard",
                                name.span,
                            );
                        }
                        None => {}
                    }
                } else {
                    self.error(
                        "T006",
                        format!("unknown const '{}' in pattern", name.text),
                        name.span,
                    );
                }
            }
            MatchPattern::Binding(name) => {
                let bound_ty = if is_top_level {
                    match scrutinee_ty {
                        Type::Optional(inner) => (**inner).clone(),
                        other => other.clone(),
                    }
                } else {
                    scrutinee_ty.clone()
                };
                self.bind_pattern_name(name, bound_ty, body_span, seen_bindings, arm_scope);
            }
            MatchPattern::Null(pat_span) => {
                if !matches!(scrutinee_ty, Type::Optional(_) | Type::Null | Type::Unknown) {
                    self.error(
                        "T005",
                        format!(
                            "expected optional type 'T?' for 'null' pattern, found {scrutinee_ty}"
                        ),
                        *pat_span,
                    );
                }
            }
            MatchPattern::Integer(_, pat_span) => {
                self.require(&Type::Int, scrutinee_ty, *pat_span);
            }
            MatchPattern::IntRange {
                start,
                end,
                inclusive,
                span: pat_span,
            } => {
                self.check_int_range_pattern(start, end, *inclusive, *pat_span, scrutinee_ty);
            }
            MatchPattern::Tuple {
                elements,
                span: pat_span,
            } => {
                self.check_tuple_pattern(
                    elements,
                    *pat_span,
                    scrutinee_ty,
                    body_span,
                    seen_bindings,
                    arm_scope,
                );
            }
            MatchPattern::Struct {
                name,
                fields,
                span: pat_span,
            } => {
                self.check_struct_pattern(
                    name,
                    fields,
                    *pat_span,
                    scrutinee_ty,
                    body_span,
                    seen_bindings,
                    arm_scope,
                );
            }
            MatchPattern::Boolean(_, pat_span) => {
                self.require(&Type::Bool, scrutinee_ty, *pat_span);
            }
            MatchPattern::String(_, pat_span) => {
                self.require(&Type::String, scrutinee_ty, *pat_span);
            }
            MatchPattern::EmptyList(pat_span) => {
                if !matches!(
                    scrutinee_ty,
                    Type::List(_) | Type::EmptyList | Type::Unknown
                ) {
                    self.error(
                        "T005",
                        format!("expected list '[T]', found {scrutinee_ty}"),
                        *pat_span,
                    );
                }
            }
            MatchPattern::ConsList {
                head,
                tail,
                span: pat_span,
            } => {
                let (elem_ty, tail_ty) = self.check_list_cons_pattern(scrutinee_ty, *pat_span);
                self.check_pattern(head, &elem_ty, body_span, false, seen_bindings, arm_scope);
                self.check_pattern(tail, &tail_ty, body_span, false, seen_bindings, arm_scope);
            }
            MatchPattern::Or { patterns, .. } => {
                let Some((first, rest)) = patterns.split_first() else {
                    return;
                };
                let mut first_seen = HashSet::new();
                let mut first_scope = arm_scope.clone();
                self.check_pattern(
                    first,
                    scrutinee_ty,
                    body_span,
                    is_top_level,
                    &mut first_seen,
                    &mut first_scope,
                );
                let mut expected_bindings: Vec<(String, Type)> = first_seen
                    .iter()
                    .filter_map(|name| {
                        first_scope
                            .get(name)
                            .map(|&sym| (name.clone(), self.symbols[sym].ty.clone()))
                    })
                    .collect();
                expected_bindings.sort_by(|a, b| a.0.cmp(&b.0));
                for alt in rest {
                    let mut alt_seen = HashSet::new();
                    let mut alt_scope = arm_scope.clone();
                    self.check_pattern(
                        alt,
                        scrutinee_ty,
                        body_span,
                        is_top_level,
                        &mut alt_seen,
                        &mut alt_scope,
                    );
                    let mut alt_bindings: Vec<(String, Type)> = alt_seen
                        .iter()
                        .filter_map(|name| {
                            alt_scope
                                .get(name)
                                .map(|&sym| (name.clone(), self.symbols[sym].ty.clone()))
                        })
                        .collect();
                    alt_bindings.sort_by(|a, b| a.0.cmp(&b.0));
                    if alt_bindings.len() != expected_bindings.len()
                        || alt_bindings
                            .iter()
                            .zip(&expected_bindings)
                            .any(|((an, at), (en, et))| an != en || !self.types_compatible(at, et))
                    {
                        self.error(
                            "T005",
                            "or-pattern alternatives must bind the same names with matching types",
                            alt.span(),
                        );
                    }
                }
                for (name, _) in &expected_bindings {
                    if !seen_bindings.insert(name.clone()) {
                        self.error("T004", "duplicate pattern binding", first.span());
                    } else if let Some(&sym) = first_scope.get(name) {
                        arm_scope.insert(name.clone(), sym);
                    }
                }
            }
            MatchPattern::EnumVariant {
                enum_name,
                variant,
                args,
                span: pat_span,
            } => {
                if self.check_builtin_enum_pattern(
                    enum_name,
                    variant,
                    args,
                    *pat_span,
                    scrutinee_ty,
                    body_span,
                    seen_bindings,
                    arm_scope,
                ) {
                    return;
                }
                let expected_enum = Type::Enum(enum_name.text.clone());
                self.require(&expected_enum, scrutinee_ty, *pat_span);
                if let Some(entry) = self
                    .enums
                    .get(&enum_name.text)
                    .cloned()
                    .filter(|_| self.type_name_visible(&enum_name.text))
                {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: enum_name.span,
                        symbol: entry.symbol,
                    });
                    if let Some(&vsym) = entry.variant_symbols.get(&variant.text) {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: variant.span,
                            symbol: vsym,
                        });
                    }
                    if let Some(var_schema) = entry.variants.iter().find(|v| v.name == variant.text)
                    {
                        match (&var_schema.fields, args) {
                            (EnumVariantFieldsSchema::Unit, EnumPatternArgs::Unit) => {}
                            (EnumVariantFieldsSchema::Unit, _) => {
                                self.error(
                                    "T013",
                                    format!(
                                        "unit enum variant '{}::{}' has no fields to destructure",
                                        enum_name.text, variant.text
                                    ),
                                    *pat_span,
                                );
                            }
                            (
                                EnumVariantFieldsSchema::Tuple(types),
                                EnumPatternArgs::Tuple(subpats),
                            ) => {
                                if subpats.len() != types.len() {
                                    self.error(
                                        "T013",
                                        format!(
                                            "enum variant '{}::{}' expects {} binding(s), found {}",
                                            enum_name.text,
                                            variant.text,
                                            types.len(),
                                            subpats.len()
                                        ),
                                        *pat_span,
                                    );
                                }
                                for (subpat, ty) in subpats.iter().zip(types) {
                                    self.check_pattern(
                                        subpat,
                                        ty,
                                        body_span,
                                        false,
                                        seen_bindings,
                                        arm_scope,
                                    );
                                }
                            }
                            (
                                EnumVariantFieldsSchema::Named(fields),
                                EnumPatternArgs::Tuple(subpats),
                            ) => {
                                if subpats.len() != fields.len() {
                                    self.error(
                                        "T013",
                                        format!(
                                            "enum variant '{}::{}' expects {} binding(s), found {}",
                                            enum_name.text,
                                            variant.text,
                                            fields.len(),
                                            subpats.len()
                                        ),
                                        *pat_span,
                                    );
                                }
                                for (subpat, (_, ty)) in subpats.iter().zip(fields) {
                                    self.check_pattern(
                                        subpat,
                                        ty,
                                        body_span,
                                        false,
                                        seen_bindings,
                                        arm_scope,
                                    );
                                }
                            }
                            (
                                EnumVariantFieldsSchema::Named(fields),
                                EnumPatternArgs::Named(field_pats),
                            ) => {
                                let mut seen_fields = HashSet::new();
                                for (field, subpat) in field_pats {
                                    if !seen_fields.insert(field.text.clone()) {
                                        self.error(
                                            "T004",
                                            format!("duplicate pattern field '{}'", field.text),
                                            field.span,
                                        );
                                    }
                                    if let Some((_, ty)) =
                                        fields.iter().find(|(n, _)| n == &field.text)
                                    {
                                        self.check_pattern(
                                            subpat,
                                            ty,
                                            body_span,
                                            false,
                                            seen_bindings,
                                            arm_scope,
                                        );
                                    } else {
                                        self.error(
                                            "T019",
                                            format!(
                                                "unknown field '{}' on variant '{}::{}'",
                                                field.text, enum_name.text, variant.text
                                            ),
                                            field.span,
                                        );
                                    }
                                }
                                for (fname, _) in fields {
                                    if !seen_fields.contains(fname) {
                                        self.error(
                                            "T019",
                                            format!(
                                                "missing field '{}' in pattern '{}::{}'",
                                                fname, enum_name.text, variant.text
                                            ),
                                            *pat_span,
                                        );
                                    }
                                }
                            }
                            _ => {
                                self.error(
                                    "T013",
                                    format!(
                                        "pattern shape does not match variant '{}::{}'",
                                        enum_name.text, variant.text
                                    ),
                                    *pat_span,
                                );
                            }
                        }
                    } else {
                        self.error(
                            "T012",
                            format!(
                                "unknown variant '{}' on enum '{}'",
                                variant.text, enum_name.text
                            ),
                            variant.span,
                        );
                    }
                } else if !enum_name.text.is_empty() {
                    self.error(
                        "T012",
                        format!("unknown enum '{}'", enum_name.text),
                        enum_name.span,
                    );
                }
            }
        }
    }
}
