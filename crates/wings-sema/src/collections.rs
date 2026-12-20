use super::*;

impl Checker {
    pub(super) fn collection(
        &mut self,
        receiver: &Type,
        method: &Name,
        arguments: &[Expr],
        scope: &HashMap<String, usize>,
        span: Span,
    ) -> Type {
        let fold = method.text == "fold";
        let Some((closure, initial)) = arguments.split_last() else {
            self.error("T013", "expected a synchronous collection callback", span);
            return Type::Unknown;
        };
        let ExprKind::Closure { parameters, body } = &closure.kind else {
            self.error("T005", "expected a local or inline closure", closure.span);
            return Type::Unknown;
        };
        if initial.len() != usize::from(fold) {
            self.error("T013", "invalid collection argument count", span);
            return Type::Unknown;
        }
        let mut inputs = Vec::new();
        if let Some(seed) = initial.first() {
            let ty = self.expression(seed, scope);
            if matches!(
                ty,
                Type::EmptyList | Type::EmptyMap | Type::Null | Type::Never | Type::Unit
            ) {
                self.error("T005", "fold requires a concrete initial value", seed.span);
                return Type::Unknown;
            }
            inputs.push(ty);
        }
        match receiver {
            Type::List(item) => inputs.push(*item.clone()),
            Type::Map(key, value) if fold => inputs.extend([*key.clone(), *value.clone()]),
            _ => {
                self.error(
                    "T005",
                    "expected a typed list or a map for fold",
                    method.span,
                );
                return Type::Unknown;
            }
        }
        if inputs.len() != parameters.len() {
            self.error(
                "T013",
                format!("expected {} callback parameters", inputs.len()),
                closure.span,
            );
            return Type::Unknown;
        }
        let mut locals = scope.clone();
        let mut seen = HashSet::new();
        for (name, ty) in parameters.iter().zip(&inputs) {
            if name.text.starts_with('$') {
                self.bind(name, SymbolKind::Local, ty.clone(), body.span, &mut locals);
            } else {
                self.bind_pattern_name(name, ty.clone(), body.span, &mut seen, &mut locals);
            }
        }
        let effects = std::mem::replace(&mut self.effects_allowed, false);
        let guard = std::mem::replace(&mut self.in_guard, true);
        let result = self.expression(body, &locals);
        self.in_guard = guard;
        self.effects_allowed = effects;
        if fold {
            self.require(&result, &inputs[0], body.span);
            return inputs.remove(0);
        }
        let element = if method.text == "filter" {
            self.require(&result, &Type::Bool, body.span);
            inputs.remove(0)
        } else {
            if result.contains_request_id()
                || matches!(
                    result,
                    Type::EmptyList
                        | Type::EmptyMap
                        | Type::Null
                        | Type::Never
                        | Type::Unit
                        | Type::Function { .. }
                        | Type::Message { .. }
                )
            {
                self.error("T005", "map requires a concrete storable result", body.span);
                return Type::Unknown;
            }
            result
        };
        self.list_elem_types
            .insert((self.source_id(), span), element.clone());
        Type::List(Box::new(element))
    }
}
