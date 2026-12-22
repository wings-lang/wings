use super::*;

impl Checker {
    pub(super) fn result_parts(&self, ty: &Type) -> Option<(&Type, &Type)> {
        let Type::Enum(name) = ty else { return None };
        if !name.starts_with("Result$g") {
            return None;
        }
        let [success, failure] = self.enums.get(name)?.variants.as_slice() else {
            return None;
        };
        match (&success.fields, &failure.fields) {
            (EnumVariantFieldsSchema::Tuple(ok), EnumVariantFieldsSchema::Tuple(err)) => {
                Some((ok.first()?, err.first()?))
            }
            _ => None,
        }
    }

    pub(super) fn check_propagation(&mut self, operand: &Type, span: Span) -> Type {
        if self.in_guard || self.in_state_initializer {
            self.error(
                "T008",
                "'?' cannot return from a guard or state initializer",
                span,
            );
            return Type::Unknown;
        }
        if let Type::Optional(inner) = operand {
            if matches!(self.current_return_type, Some(Type::Optional(_))) {
                return inner.as_ref().clone();
            }
            self.error("T005", "'?' on T? requires a nullable return type", span);
            return Type::Unknown;
        }
        if matches!(self.current_return_type, Some(Type::Optional(_))) {
            self.error(
                "T005",
                "'?' requires a nullable operand in a nullable return context",
                span,
            );
            return Type::Unknown;
        }
        let Some((_, expected)) = self
            .current_return_type
            .as_ref()
            .and_then(|ty| self.result_parts(ty))
        else {
            self.error("T005", "'?' requires a Result return type", span);
            return Type::Unknown;
        };
        let Some((ok, error)) = self.result_parts(operand) else {
            self.error("T005", "'?' requires a Result operand", span);
            return Type::Unknown;
        };
        if error != expected {
            self.error(
                "T005",
                format!("'?' requires identical error types: expected {expected}, found {error}"),
                span,
            );
            return Type::Unknown;
        }
        ok.clone()
    }

    pub(super) fn check_return_expr(
        &mut self,
        value: Option<&Expr>,
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        if self.in_guard || self.in_state_initializer || self.current_return_type.is_none() {
            self.error(
                "T008",
                "'return' is only allowed inside a function or handler body",
                span,
            );
            if let Some(expr) = value {
                self.expression(expr, scope);
            }
        } else {
            let expected = self.current_return_type.clone().unwrap();
            match value {
                Some(expr) => {
                    let actual = self.expression(expr, scope);
                    self.require(&actual, &expected, expr.span);
                    if let Type::List(ref elem) = expected {
                        self.list_elem_types
                            .insert((self.source_id(), expr.span), elem.as_ref().clone());
                    }
                }
                None => {
                    if !matches!(expected, Type::Unit | Type::Unknown) {
                        self.error(
                            "T005",
                            format!(
                                "bare 'return' requires unit return type '()', found {expected}"
                            ),
                            span,
                        );
                    }
                }
            }
        }
        Type::Never
    }

    pub(super) fn check_loop_jump(&mut self, keyword: &str, span: Span) -> Type {
        if self.in_guard || self.loop_depth == 0 {
            self.error(
                "T008",
                format!("'{keyword}' is only allowed inside a loop"),
                span,
            );
        }
        Type::Never
    }

    pub(super) fn check_assign_target(
        &mut self,
        target: &AssignTarget,
        scope: &HashMap<String, usize>,
    ) -> Type {
        if self.in_guard {
            self.error(
                "T008",
                "match guards cannot assign bindings or state",
                target.base.span,
            );
            return Type::Unknown;
        }
        let Some(symbol) = self.resolve(&target.base, scope) else {
            return Type::Unknown;
        };
        match self.symbols[symbol].kind {
            SymbolKind::State => {
                if self.in_state_initializer {
                    self.error(
                        "T008",
                        "state initializers cannot assign state bindings",
                        target.base.span,
                    );
                    return Type::Unknown;
                }
            }
            SymbolKind::Local => {
                if !self.mutable_symbols.contains(&symbol) {
                    self.error(
                        "T008",
                        format!(
                            "cannot assign to immutable binding '{}'; declare it with 'var'",
                            target.base.text
                        ),
                        target.base.span,
                    );
                    return Type::Unknown;
                }
            }
            _ => {
                self.error(
                    "T008",
                    "only 'state' and 'var' bindings can be assigned",
                    target.base.span,
                );
                return Type::Unknown;
            }
        }
        let mut current_ty = self.symbols[symbol].ty.clone();
        for field in &target.fields {
            let next_ty = match &current_ty {
                Type::Struct(struct_name) => self
                    .structs
                    .get(struct_name)
                    .and_then(|(_, fields)| fields.iter().find(|(f, _)| f == &field.text))
                    .map(|(_, field_ty)| field_ty.clone()),
                _ => None,
            };
            if let Some(field_ty) = next_ty {
                current_ty = field_ty;
            } else {
                self.error("T019", "unknown field or non-struct target", field.span);
                return Type::Unknown;
            }
        }
        current_ty
    }

    pub(super) fn block(&mut self, block: &Block, scope: &mut HashMap<String, usize>) -> Type {
        let mut diverged = false;
        for statement in &block.statements {
            match statement {
                Statement::While { condition, body } => {
                    let condition_type = self.expression(condition, scope);
                    self.require(&condition_type, &Type::Bool, condition.span);
                    self.loop_depth += 1;
                    let result = self.block(body, &mut scope.clone());
                    self.loop_depth -= 1;
                    self.require(&result, &Type::Unit, body.span);
                }
                Statement::ForRange {
                    binding,
                    start,
                    end,
                    body,
                    ..
                } => {
                    if !binding.text.is_empty()
                        && binding.text != "_"
                        && !is_snake_case(&binding.text)
                    {
                        self.error(
                            "T020",
                            "loop variable names must use snake_case",
                            binding.span,
                        );
                    }
                    let start_ty = self.expression(start, scope);
                    self.require(&start_ty, &Type::Int, start.span);
                    let end_ty = self.expression(end, scope);
                    self.require(&end_ty, &Type::Int, end.span);
                    let mut inner_scope = scope.clone();
                    if binding.text != "_" && !binding.text.is_empty() {
                        inner_scope.remove(&binding.text);
                        self.bind(
                            binding,
                            SymbolKind::Local,
                            Type::Int,
                            body.span,
                            &mut inner_scope,
                        );
                    }
                    self.loop_depth += 1;
                    let result = self.block(body, &mut inner_scope);
                    self.loop_depth -= 1;
                    self.require(&result, &Type::Unit, body.span);
                }
                Statement::ForList {
                    binding,
                    list,
                    body,
                    ..
                } => {
                    if !binding.text.is_empty()
                        && binding.text != "_"
                        && !is_snake_case(&binding.text)
                    {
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
                                format!("for-in loop expects a list '[T]', bytes or json, found {list_ty}"),
                                list.span,
                            );
                            Type::Unknown
                        }
                    };
                    let mut inner_scope = scope.clone();
                    if binding.text != "_" && !binding.text.is_empty() {
                        inner_scope.remove(&binding.text);
                        self.bind(
                            binding,
                            SymbolKind::Local,
                            elem_ty,
                            body.span,
                            &mut inner_scope,
                        );
                    }
                    self.loop_depth += 1;
                    let result = self.block(body, &mut inner_scope);
                    self.loop_depth -= 1;
                    self.require(&result, &Type::Unit, body.span);
                }
                Statement::ForMap {
                    key,
                    value,
                    map,
                    body,
                    ..
                } => {
                    for b in [key, value] {
                        if !b.text.is_empty() && b.text != "_" && !is_snake_case(&b.text) {
                            self.error("T020", "loop variable names must use snake_case", b.span);
                        }
                    }
                    if !key.text.is_empty() && key.text != "_" && key.text == value.text {
                        self.error(
                            "T004",
                            format!("duplicate loop binding '{}'", value.text),
                            value.span,
                        );
                    }
                    let map_ty = self.expression(map, scope);
                    let (key_ty, val_ty) = match &map_ty {
                        Type::Map(k, v) => {
                            self.map_types.insert(
                                (self.source_id(), map.span),
                                (k.as_ref().clone(), v.as_ref().clone()),
                            );
                            (k.as_ref().clone(), v.as_ref().clone())
                        }
                        Type::EmptyMap => {
                            self.error(
                                "T002",
                                "cannot iterate over unannotated empty map '#{}'; add a ': map<K, V>' annotation",
                                map.span,
                            );
                            (Type::Unknown, Type::Unknown)
                        }
                        Type::Unknown => (Type::Unknown, Type::Unknown),
                        _ => {
                            self.error(
                                "T005",
                                format!(
                                    "for (k, v) loop expects a map 'map<K, V>', found {map_ty}"
                                ),
                                map.span,
                            );
                            (Type::Unknown, Type::Unknown)
                        }
                    };
                    let mut inner_scope = scope.clone();
                    if key.text != "_" && !key.text.is_empty() {
                        inner_scope.remove(&key.text);
                        self.bind(key, SymbolKind::Local, key_ty, body.span, &mut inner_scope);
                    }
                    if value.text != "_" && !value.text.is_empty() && value.text != key.text {
                        inner_scope.remove(&value.text);
                        self.bind(
                            value,
                            SymbolKind::Local,
                            val_ty,
                            body.span,
                            &mut inner_scope,
                        );
                    }
                    self.loop_depth += 1;
                    let result = self.block(body, &mut inner_scope);
                    self.loop_depth -= 1;
                    self.require(&result, &Type::Unit, body.span);
                }
                Statement::MapAssign {
                    target,
                    key,
                    value,
                    span,
                    ..
                } => {
                    let target_ty = self.check_assign_target(target, scope);
                    let key_actual = self.expression(key, scope);
                    let val_actual = self.expression(value, scope);
                    match target_ty {
                        Type::Map(key_ty, val_ty) => {
                            self.require(&key_actual, &key_ty, key.span);
                            self.require(&val_actual, &val_ty, value.span);
                            if let Type::List(ref elem) = *val_ty {
                                self.list_elem_types
                                    .insert((self.source_id(), value.span), elem.as_ref().clone());
                            }
                            if let Type::Map(ref k, ref v) = *val_ty {
                                self.map_types.insert(
                                    (self.source_id(), value.span),
                                    (k.as_ref().clone(), v.as_ref().clone()),
                                );
                            }
                            self.map_types
                                .insert((self.source_id(), *span), (*key_ty, *val_ty));
                        }
                        Type::Unknown => {}
                        _ => {
                            self.error(
                                "T005",
                                "subscript assignment requires a Map variable, state, or struct field",
                                target.span,
                            );
                        }
                    }
                }
                Statement::Assign {
                    target,
                    operator,
                    value,
                } => {
                    let target_ty = self.check_assign_target(target, scope);
                    let actual = self.expression(value, scope);
                    match operator {
                        None => {
                            self.require(&actual, &target_ty, value.span);
                            if let Type::List(ref elem) = target_ty {
                                self.list_elem_types
                                    .insert((self.source_id(), value.span), elem.as_ref().clone());
                            }
                        }
                        Some(BinaryOperator::Add) => {
                            if matches!(
                                target_ty,
                                Type::Int
                                    | Type::Duration
                                    | Type::Size
                                    | Type::String
                                    | Type::Bytes
                            ) {
                                self.require(&actual, &target_ty, value.span);
                            } else if !matches!(target_ty, Type::Unknown) {
                                self.error(
                                    "T005",
                                    format!(
                                        "'+=' requires int, duration, size, str or bytes, found {target_ty}"
                                    ),
                                    target.span,
                                );
                            }
                        }
                        Some(BinaryOperator::Subtract) => {
                            if matches!(target_ty, Type::Int | Type::Duration | Type::Size) {
                                self.require(&actual, &target_ty, value.span);
                            } else if !matches!(target_ty, Type::Unknown) {
                                self.error(
                                    "T005",
                                    format!(
                                        "'-=' requires int, duration or size, found {target_ty}"
                                    ),
                                    target.span,
                                );
                            }
                        }
                        Some(_) => {
                            self.require(&target_ty, &Type::Int, target.span);
                            self.require(&actual, &Type::Int, value.span);
                        }
                    }
                }
                Statement::Let {
                    mutable,
                    name,
                    ty,
                    value,
                } => {
                    if !name.text.is_empty() && name.text != "_" && !is_snake_case(&name.text) {
                        self.error(
                            "T020",
                            "local variable names must use snake_case",
                            name.span,
                        );
                    }
                    let actual = self.expression(value, scope);
                    let declared = ty.as_ref().map(|ty_expr| self.resolve_type(ty_expr));
                    let bound_ty = if let Some(declared) = declared {
                        self.require(&actual, &declared, value.span);
                        if let Type::List(ref elem) = declared {
                            self.list_elem_types
                                .insert((self.source_id(), value.span), elem.as_ref().clone());
                        }
                        declared
                    } else if actual == Type::Null {
                        self.error(
                            "T002",
                            "cannot infer optional type from 'null'; add an explicit ': T?' annotation",
                            name.span,
                        );
                        Type::Unknown
                    } else if actual == Type::EmptyList {
                        self.error(
                            "T002",
                            "cannot infer list element type from '[]'; add an explicit ': [T]' annotation",
                            name.span,
                        );
                        Type::Unknown
                    } else if actual == Type::EmptyMap {
                        self.error(
                            "T002",
                            "cannot infer map type from '#{}'; add an explicit ': map<K, V>' annotation",
                            name.span,
                        );
                        Type::Unknown
                    } else {
                        actual
                    };
                    if matches!(bound_ty, Type::Optional(_)) {
                        self.optional_expr_types
                            .insert((self.source_id(), name.span), bound_ty.clone());
                    }
                    let before = self.symbols.len();
                    self.bind(
                        name,
                        SymbolKind::Local,
                        bound_ty,
                        Span::new(value.span.end, block.span.end),
                        scope,
                    );
                    if *mutable && self.symbols.len() > before {
                        self.mutable_symbols.insert(before);
                    }
                }
                Statement::LetElse {
                    pattern,
                    value,
                    guards,
                    else_branch,
                    ..
                } => {
                    let else_ty = self.block(else_branch, &mut scope.clone());
                    if !matches!(else_ty, Type::Never | Type::Unknown) {
                        self.error(
                            "T005",
                            "'let ... else' branch must diverge (return, break, continue, or fail)",
                            else_branch.span,
                        );
                    }
                    let val_ty = self.expression(value, scope);
                    if guards.is_empty()
                        && matches!(pattern.as_ref(), MatchPattern::Binding(_))
                        && !matches!(
                            val_ty,
                            Type::Optional(_) | Type::Null | Type::Unknown | Type::Never
                        )
                    {
                        self.error(
                            "T005",
                            format!(
                                "'let ... else' requires an optional type 'T?', found {val_ty}"
                            ),
                            value.span,
                        );
                    }
                    let mut seen_bindings = HashSet::new();
                    let binding_span = Span::new(else_branch.span.end, block.span.end);
                    self.check_pattern(
                        pattern,
                        &val_ty,
                        binding_span,
                        true,
                        &mut seen_bindings,
                        scope,
                    );
                    for (guard_pat, guard_expr) in guards {
                        let guard_ty = self.expression(guard_expr, scope);
                        let Some(guard_pat) = guard_pat else {
                            self.require(&guard_ty, &Type::Bool, guard_expr.span);
                            continue;
                        };
                        self.check_pattern(
                            guard_pat,
                            &guard_ty,
                            binding_span,
                            true,
                            &mut seen_bindings,
                            scope,
                        );
                    }
                }
                Statement::Expr(value) => {
                    let ty = self.expression(value, scope);
                    if self.result_parts(&ty).is_some() {
                        self.warn(
                            "W002",
                            "unused Result value; handle the error, propagate with '?', or ignore explicitly with 'let _ = ...'",
                            value.span,
                        );
                    }
                    if ty == Type::Never {
                        diverged = true;
                    }
                }
            }
        }
        match &block.tail {
            Some(tail) => self.expression(tail, scope),
            None if diverged => Type::Never,
            None => Type::Unit,
        }
    }
}
