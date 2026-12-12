use super::builtin_enums::{pattern_case, pattern_key};
use super::exhaustiveness::{PatternCoverage, patterns_coverage, unreachable_after_prefix};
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
                self.error("T020", "pattern bindings must use snake_case", binding.span);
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
                | Type::Bool
                | Type::String
                | Type::List(_)
                | Type::EmptyList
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
                    "match supports int, bool, str, [T], enum, optional and pid, found {scrutinee_ty}"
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
        let seen_patterns: Vec<_> = arms.iter().map(|arm| &arm.pattern).collect();
        let coverage = patterns_coverage(&seen_patterns, &scrutinee_ty, &self.enums);
        let fully_covered_from = if coverage == PatternCoverage::Exhaustive {
            unreachable_after_prefix(&seen_patterns, &scrutinee_ty, &self.enums)
        } else {
            None
        };

        for (arm_index, arm) in arms.iter().enumerate() {
            let already_exhaustive = fully_covered_from.is_some_and(|first| arm_index >= first);
            let duplicate = match pattern_case(&arm.pattern, &scrutinee_ty) {
                Some(case) => !cases.insert(case),
                None => !nested_patterns.insert(pattern_key(&arm.pattern)),
            };
            if already_exhaustive || duplicate {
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
            let arm_ty = self.block(&arm.body, &mut arm_scope);
            if let Some(expected) = &mut expected_result {
                *expected = self.join_branch_types(expected, &arm_ty, arm.body.span);
            } else {
                expected_result = Some(arm_ty);
            }
        }

        if scrutinee_ty != Type::Unknown && coverage == PatternCoverage::NonExhaustive {
            self.error(
                "T005",
                "non-exhaustive match; add missing cases or a '_' fallback arm",
                span,
            );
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
                self.bind_pattern_name(head, elem_ty, body_span, seen_bindings, arm_scope);
                self.bind_pattern_name(tail, tail_ty, body_span, seen_bindings, arm_scope);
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
                        span: enum_name.span,
                        symbol: entry.symbol,
                    });
                    if let Some(&vsym) = entry.variant_symbols.get(&variant.text) {
                        self.references.push(Reference {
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
