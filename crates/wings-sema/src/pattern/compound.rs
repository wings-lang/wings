use crate::exhaustiveness::int::{ResolvedIntRange, resolve_int_range};
use crate::*;
use wings_syntax::ast::IntPatternBound;

impl Checker {
    pub(crate) fn bind_pattern_name(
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

    pub(crate) fn check_int_bound_const(&mut self, bound: &IntPatternBound) {
        let IntPatternBound::Const(name) = bound else {
            return;
        };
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
                Some(ConstValue::Int(_)) => {}
                _ => {
                    self.error(
                        "T005",
                        format!(
                            "range pattern bound '{}' must be an int constant",
                            name.text
                        ),
                        name.span,
                    );
                }
            }
        } else {
            self.error(
                "T006",
                format!("unknown const '{}' in range pattern", name.text),
                name.span,
            );
        }
    }

    pub(crate) fn check_int_range_pattern(
        &mut self,
        start: &Option<IntPatternBound>,
        end: &Option<IntPatternBound>,
        inclusive: bool,
        pat_span: Span,
        scrutinee_ty: &Type,
    ) {
        self.require(&Type::Int, scrutinee_ty, pat_span);
        if let Some(bound) = start {
            self.check_int_bound_const(bound);
        }
        if let Some(bound) = end {
            self.check_int_bound_const(bound);
        }
        if matches!(
            resolve_int_range(start, end, inclusive, &self.const_values),
            ResolvedIntRange::Empty
        ) {
            self.error(
                "T005",
                "empty integer range pattern cannot match any value",
                pat_span,
            );
        }
    }

    pub(crate) fn check_tuple_pattern(
        &mut self,
        elements: &[MatchPattern],
        pat_span: Span,
        scrutinee_ty: &Type,
        body_span: Span,
        seen_bindings: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) {
        match scrutinee_ty {
            Type::Tuple(item_tys) => {
                if elements.len() != item_tys.len() {
                    self.error(
                        "T013",
                        format!(
                            "tuple pattern expects {} element(s), found {}",
                            item_tys.len(),
                            elements.len()
                        ),
                        pat_span,
                    );
                }
                for (subpat, item_ty) in elements.iter().zip(item_tys) {
                    self.check_pattern(subpat, item_ty, body_span, false, seen_bindings, arm_scope);
                }
            }
            Type::Unknown => {
                for subpat in elements {
                    self.check_pattern(
                        subpat,
                        &Type::Unknown,
                        body_span,
                        false,
                        seen_bindings,
                        arm_scope,
                    );
                }
            }
            other => {
                self.error(
                    "T005",
                    format!("expected tuple for tuple pattern, found {other}"),
                    pat_span,
                );
            }
        }
    }

    pub(crate) fn check_struct_pattern(
        &mut self,
        name: &Name,
        fields: &[(Name, MatchPattern)],
        ctx: super::PatternMatchCtx<'_>,
        seen_bindings: &mut HashSet<String>,
        arm_scope: &mut HashMap<String, usize>,
    ) {
        let super::PatternMatchCtx {
            pat_span,
            scrutinee_ty,
            body_span,
        } = ctx;
        let expected = Type::Struct(name.text.clone());
        self.require(&expected, scrutinee_ty, pat_span);
        let Some((sym, schema)) = self
            .structs
            .get(&name.text)
            .cloned()
            .filter(|_| self.type_name_visible(&name.text))
        else {
            if !name.text.is_empty() {
                self.error("T002", format!("unknown struct '{}'", name.text), name.span);
            }
            return;
        };
        self.references.push(Reference {
            source: self.source_id(),
            span: name.span,
            symbol: sym,
        });
        let mut seen_fields = HashSet::new();
        for (field, subpat) in fields {
            if !seen_fields.insert(field.text.clone()) {
                self.error(
                    "T004",
                    format!("duplicate pattern field '{}'", field.text),
                    field.span,
                );
            }
            if let Some((_, ty)) = schema.iter().find(|(n, _)| n == &field.text) {
                self.check_pattern(subpat, ty, body_span, false, seen_bindings, arm_scope);
            } else {
                self.error(
                    "T019",
                    format!("unknown field '{}' on struct '{}'", field.text, name.text),
                    field.span,
                );
            }
        }
    }
}
