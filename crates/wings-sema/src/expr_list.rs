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

    pub(super) fn check_list_comprehension(
        &mut self,
        binding: &Name,
        list: &Expr,
        conditions: &[(Option<MatchPattern>, Expr)],
        body: &Expr,
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        if !binding.text.is_empty() && binding.text != "_" && !is_snake_case(&binding.text) {
            self.error(
                "T020",
                "loop variable names must use snake_case",
                binding.span,
            );
        }
        let list_ty = self.expression(list, scope);
        let elem_ty = match &list_ty {
            Type::Bytes => Type::Int,
            Type::Json => Type::Json,
            Type::List(elem) => {
                self.list_elem_types
                    .insert((self.source_id(), list.span), elem.as_ref().clone());
                elem.as_ref().clone()
            }
            Type::EmptyList | Type::Unknown => Type::Unknown,
            _ => {
                self.error(
                    "T005",
                    format!(
                        "list comprehension expects a list '[T]', bytes or json, found {list_ty}"
                    ),
                    list.span,
                );
                Type::Unknown
            }
        };
        let mut inner_scope = scope.clone();
        if binding.text != "_" && !binding.text.is_empty() {
            inner_scope.remove(&binding.text);
            self.bind(binding, SymbolKind::Local, elem_ty, span, &mut inner_scope);
        }
        let mut seen_bindings = HashSet::new();
        for (pattern, value) in conditions {
            let val_ty = self.expression(value, &inner_scope);
            let Some(pattern) = pattern else {
                self.require(&val_ty, &Type::Bool, value.span);
                continue;
            };
            if matches!(pattern, MatchPattern::Binding(_))
                && !matches!(
                    val_ty,
                    Type::Optional(_) | Type::Null | Type::Unknown | Type::Never
                )
            {
                self.error(
                    "T005",
                    format!("'if let' requires an optional type 'T?', found {val_ty}"),
                    value.span,
                );
            }
            self.check_pattern(
                pattern,
                &val_ty,
                Span::new(value.span.end, span.end),
                true,
                &mut seen_bindings,
                &mut inner_scope,
            );
        }
        let body_ty = self.expression(body, &inner_scope);
        if body_ty.contains_request_id() {
            self.error(
                "T002",
                format!("type '{body_ty}' cannot be stored in a list"),
                body.span,
            );
            return Type::Unknown;
        }
        if matches!(body_ty, Type::Unknown | Type::Never) && list_ty == Type::EmptyList {
            return Type::EmptyList;
        }
        if matches!(body_ty, Type::Never) {
            return Type::EmptyList;
        }
        if matches!(body_ty, Type::Unknown) {
            return Type::Unknown;
        }
        self.list_elem_types
            .insert((self.source_id(), span), body_ty.clone());
        Type::List(Box::new(body_ty))
    }

    pub(super) fn check_slice(
        &mut self,
        receiver: &Expr,
        start: Option<&Expr>,
        end: Option<&Expr>,
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let recv_ty = self.expression(receiver, scope);
        if let Some(start) = start {
            let start_ty = self.expression(start, scope);
            self.require(&start_ty, &Type::Int, start.span);
        }
        if let Some(end) = end {
            let end_ty = self.expression(end, scope);
            self.require(&end_ty, &Type::Int, end.span);
        }
        match recv_ty {
            Type::Bytes | Type::String => recv_ty,
            Type::Unknown => Type::Unknown,
            _ => {
                self.error("T005", "range slice requires 'bytes' or 'str'", span);
                Type::Unknown
            }
        }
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
