use super::*;

impl Checker {
    pub(super) fn check_list_literal(
        &mut self,
        elements: &[Expr],
        tail: Option<&Expr>,
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        if elements.is_empty() {
            if let Some(tail_expr) = tail {
                let tail_ty = self.expression(tail_expr, scope);
                return match &tail_ty {
                    Type::List(elem) => {
                        self.list_elem_types
                            .insert((self.source_id(), span), elem.as_ref().clone());
                        tail_ty
                    }
                    Type::EmptyList | Type::Unknown => tail_ty,
                    _ => {
                        self.error(
                            "T002",
                            format!("list tail must be a list, found {tail_ty}"),
                            tail_expr.span,
                        );
                        Type::Unknown
                    }
                };
            }
            return Type::EmptyList;
        }
        let mut elem_ty: Option<Type> = None;
        for elem in elements {
            let ty = self.expression(elem, scope);
            if ty.contains_request_id() || matches!(ty, Type::Never) {
                self.error(
                    "T002",
                    format!("type '{ty}' cannot be stored in a list"),
                    elem.span,
                );
                continue;
            }
            elem_ty = Some(match elem_ty {
                None => ty,
                Some(prev) => self.join_branch_types(&prev, &ty, elem.span),
            });
        }
        let mut elem_ty = elem_ty.unwrap_or(Type::Unknown);
        if let Some(tail_expr) = tail {
            let tail_ty = self.expression(tail_expr, scope);
            match &tail_ty {
                Type::List(tail_elem) => {
                    elem_ty = self.join_branch_types(&elem_ty, tail_elem, tail_expr.span);
                }
                Type::EmptyList | Type::Unknown => {}
                _ => {
                    self.error(
                        "T002",
                        format!("list tail must be a list, found {tail_ty}"),
                        tail_expr.span,
                    );
                }
            }
        }
        self.list_elem_types
            .insert((self.source_id(), span), elem_ty.clone());
        Type::List(Box::new(elem_ty))
    }

    pub(super) fn check_list_cons_pattern(
        &mut self,
        scrutinee_ty: &Type,
        pat_span: Span,
    ) -> (Type, Type) {
        match scrutinee_ty {
            Type::List(elem) => {
                self.list_elem_types
                    .insert((self.source_id(), pat_span), elem.as_ref().clone());
                (elem.as_ref().clone(), scrutinee_ty.clone())
            }
            Type::EmptyList | Type::Unknown => (Type::Unknown, scrutinee_ty.clone()),
            _ => {
                self.error(
                    "T005",
                    format!("expected list '[T]', found {scrutinee_ty}"),
                    pat_span,
                );
                (Type::Unknown, Type::Unknown)
            }
        }
    }
}
