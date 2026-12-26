use super::*;
use wings_stdlib::Kind;

fn builtin(kind: Kind, receiver: Option<&TypeExpr>, span: Span) -> Option<TypeExpr> {
    let ty = match kind {
        Kind::Optional(inner) => {
            let value = builtin(*inner, receiver, span)?;
            if matches!(value.kind, TypeKind::Optional(_)) {
                return Some(value);
            }
            TypeKind::Optional(Box::new(value))
        }
        Kind::Element => {
            let TypeKind::List(item) = &receiver?.kind else {
                return None;
            };
            return Some(*item.clone());
        }
        Kind::Mapped
        | Kind::Decoded
        | Kind::Accumulator
        | Kind::Predicate
        | Kind::Transform
        | Kind::Step
        | Kind::MapStep => return None,
        Kind::Items(inner) => TypeKind::List(Box::new(builtin(*inner, receiver, span)?)),
        Kind::List | Kind::Map => return receiver.cloned(),
        Kind::Key | Kind::Value => {
            let TypeKind::Map(key, value) = &receiver?.kind else {
                return None;
            };
            return Some(if kind == Kind::Key {
                *key.clone()
            } else {
                *value.clone()
            });
        }
        _ => return Some(named(&kind.to_string(), span)),
    };
    Some(TypeExpr { kind: ty, span })
}

fn receiver_kind(ty: &TypeExpr) -> Option<Kind> {
    match &ty.kind {
        TypeKind::Map(..) => Some(Kind::Map),
        TypeKind::List(inner) => match &inner.kind {
            TypeKind::Named(name) if name.text == "str" => Some(Kind::Items(&Kind::Str)),
            _ => Some(Kind::List),
        },
        TypeKind::Named(name) => match name.text.as_str() {
            "str" => Some(Kind::Str),
            "json" => Some(Kind::Json),
            "int" => Some(Kind::Int),
            "float" => Some(Kind::Float),
            "bool" => Some(Kind::Bool),
            "bytes" => Some(Kind::Bytes),
            _ => None,
        },
        _ => None,
    }
}

impl Pass<'_, '_> {
    pub(super) fn expr(
        &mut self,
        expr: &mut Expr,
        scope: &Scope,
        expected: Option<&TypeExpr>,
    ) -> Option<TypeExpr> {
        if self.depth >= 96 || self.diagnostics.len() >= MAX_DIAGNOSTICS {
            return None;
        }
        self.depth += 1;
        let output = self.visit(expr, scope, expected);
        self.depth -= 1;
        output
    }

    fn visit(
        &mut self,
        expr: &mut Expr,
        scope: &Scope,
        expected: Option<&TypeExpr>,
    ) -> Option<TypeExpr> {
        use ExprKind::*;
        let span = expr.span;
        let mut receiver_type = None;
        if let MethodCall {
            receiver,
            method,
            arguments,
        } = &mut expr.kind
            && self
                .local_functions
                .get(&method.text)
                .or_else(|| self.catalog.functions.get(&method.text))
                .and_then(|(params, _)| params.first())
                .is_some_and(|param| param.name.text == "this")
        {
            let ty = self.expr(receiver, scope, None);
            if ty
                .as_ref()
                .and_then(receiver_kind)
                .and_then(|kind| wings_stdlib::method(kind, &method.text))
                .is_none()
            {
                arguments.insert(
                    0,
                    std::mem::replace(receiver.as_mut(), Expr { kind: Error, span }),
                );
                expr.kind = Call {
                    callee: method.clone(),
                    arguments: std::mem::take(arguments),
                };
            }
            receiver_type = Some(ty);
        }
        let inferred = match &mut expr.kind {
            Integer(_) => named("int", span),
            Float(_) => named("float", span),
            Boolean(_) => named("bool", span),
            String(_) => named("str", span),
            Bytes(_) => named("bytes", span),
            Name(name) => return scope.get(&name.text).cloned(),
            InterpolatedString(parts) => {
                for part in parts {
                    if let InterpolatedPart::Expr(value) = part {
                        self.expr(value, scope, None);
                    }
                }
                named("str", span)
            }
            List { elements, tail } => {
                let hint = expected.and_then(|ty| match &ty.kind {
                    TypeKind::List(inner) => Some(inner.as_ref()),
                    _ => None,
                });
                let mut element = None;
                for value in elements {
                    element = self.expr(value, scope, hint).or(element);
                }
                let rest = tail
                    .as_mut()
                    .and_then(|value| self.expr(value, scope, expected));
                return element
                    .map(|ty| TypeExpr {
                        kind: TypeKind::List(Box::new(ty)),
                        span,
                    })
                    .or(rest)
                    .or_else(|| expected.cloned());
            }
            ListComprehension {
                binding,
                list,
                conditions,
                body,
            } => {
                let list_ty = self.expr(list, scope, None);
                let item_ty = match list_ty.as_ref().map(|ty| &ty.kind) {
                    Some(TypeKind::List(inner)) => Some(*inner.clone()),
                    Some(TypeKind::Named(name)) if name.text == "bytes" => {
                        Some(named("int", binding.span))
                    }
                    Some(TypeKind::Named(name)) if name.text == "json" => {
                        Some(named("json", binding.span))
                    }
                    _ => None,
                };
                let mut inner = scope.clone();
                bind(&mut inner, binding, item_ty);
                for (pattern, guard) in conditions {
                    let actual = self.expr(guard, &inner, None);
                    if let Some(pattern) = pattern {
                        self.pattern(pattern, actual.as_ref(), &mut inner);
                    }
                }
                let hint = expected.and_then(|ty| match &ty.kind {
                    TypeKind::List(inner) => Some(inner.as_ref()),
                    _ => None,
                });
                let elem = self.expr(body, &inner, hint);
                return elem
                    .map(|ty| TypeExpr {
                        kind: TypeKind::List(Box::new(ty)),
                        span,
                    })
                    .or_else(|| expected.cloned());
            }
            Map(entries) => {
                let mut output = expected.cloned();
                for (key, value) in entries {
                    let key = self.expr(key, scope, None);
                    let value = self.expr(value, scope, None);
                    if let (Some(key), Some(value)) = (key, value) {
                        output = Some(TypeExpr {
                            kind: TypeKind::Map(Box::new(key), Box::new(value)),
                            span,
                        });
                    }
                }
                return output;
            }
            StructInit { name, base, fields } => {
                if let Some(base) = base {
                    self.expr(base, scope, None);
                }
                for (key, value) in fields {
                    let hint =
                        self.catalog.records.get(&name.text).and_then(|fields| {
                            fields.iter().find(|field| field.name.text == key.text)
                        });
                    self.expr(value, scope, hint.map(|field| &field.ty));
                }
                named(&name.text, span)
            }
            Field { value, name } => {
                let ty = self.expr(value, scope, None)?;
                let field = self
                    .catalog
                    .records
                    .get(&type_key(&ty))?
                    .iter()
                    .find(|field| field.name.text == name.text)?;
                field.ty.clone()
            }
            Slice {
                receiver,
                start,
                end,
            } => {
                let ty = self.expr(receiver, scope, None);
                if let Some(start) = start {
                    self.expr(start, scope, Some(&named("int", start.span)));
                }
                if let Some(end) = end {
                    self.expr(end, scope, Some(&named("int", end.span)));
                }
                return ty;
            }
            MethodCall {
                receiver,
                method,
                arguments,
            } => {
                let ty = receiver_type.unwrap_or_else(|| self.expr(receiver, scope, None));
                if let Some((
                    Expr {
                        kind: Closure { parameters, body },
                        ..
                    },
                    initial,
                )) = arguments.split_last_mut()
                {
                    let mut inputs = Vec::new();
                    for value in initial {
                        inputs.push(self.expr(value, scope, None));
                    }
                    let seed = inputs.first().cloned().flatten();
                    match ty.as_ref().map(|ty| &ty.kind) {
                        Some(TypeKind::List(item)) => inputs.push(Some(*item.clone())),
                        Some(TypeKind::Map(key, value)) => {
                            inputs.extend([Some(*key.clone()), Some(*value.clone())])
                        }
                        _ => {}
                    }
                    let mut inner = scope.clone();
                    for (param, input) in parameters.iter().zip(inputs) {
                        bind(&mut inner, param, input);
                    }
                    let result = self.expr(body, &inner, seed.as_ref());
                    return match method.text.as_str() {
                        "filter" => ty,
                        "map" => result.map(|item| TypeExpr {
                            kind: TypeKind::List(Box::new(item)),
                            span,
                        }),
                        "fold" => seed,
                        _ => {
                            let entry =
                                wings_stdlib::method(receiver_kind(ty.as_ref()?)?, &method.text)?;
                            builtin(entry.result, ty.as_ref(), span)
                        }
                    };
                }
                for arg in arguments {
                    self.expr(arg, scope, None);
                }
                if method.text == "$index" {
                    let inner = match ty?.kind {
                        TypeKind::List(item) | TypeKind::Map(_, item) => item,
                        TypeKind::Named(name) if name.text == "json" => {
                            Box::new(named("json", span))
                        }
                        _ => return None,
                    };
                    if matches!(inner.kind, TypeKind::Optional(_)) {
                        return Some(*inner);
                    }
                    return Some(TypeExpr {
                        kind: TypeKind::Optional(inner),
                        span,
                    });
                }
                let entry = wings_stdlib::method(receiver_kind(ty.as_ref()?)?, &method.text)?;
                return builtin(entry.result, ty.as_ref(), span);
            }
            Call { callee, arguments } => {
                let signature = self
                    .local_functions
                    .get(&callee.text)
                    .or_else(|| self.catalog.functions.get(&callee.text))
                    .cloned();
                let template = if signature.is_some() {
                    None
                } else {
                    let base = self
                        .generics
                        .instances
                        .iter()
                        .find(|(_, _, instance)| *instance == callee.text)
                        .map_or(callee.text.as_str(), |(base, _, _)| base.text.as_str());
                    match self.catalog.templates.get(base) {
                        Some((_, TemplateShape::Function(params, _))) => Some(params.clone()),
                        _ => None,
                    }
                };
                if let Some((params, _)) = &signature
                    && let Err(diagnostic) =
                        super::arguments::assign(params, arguments, callee.span)
                {
                    self.diagnostics.push(diagnostic);
                    return None;
                }
                if let Some(params) = &template
                    && let Err(diagnostic) =
                        super::arguments::assign(params, arguments, callee.span)
                {
                    self.diagnostics.push(diagnostic);
                    return None;
                }
                let actual: Vec<_> = arguments
                    .iter_mut()
                    .enumerate()
                    .map(|(index, value)| {
                        if let Some(ty) = receiver_type.take() {
                            return (index, (None, ty));
                        }
                        let (slot, value) = match &mut value.kind {
                            Argument { slot, value, .. } => (*slot, value.as_mut()),
                            _ => (index, value),
                        };
                        let hint = signature.as_ref().and_then(|(params, _)| params.get(slot));
                        (
                            slot,
                            (None, self.expr(value, scope, hint.map(|param| &param.ty))),
                        )
                    })
                    .collect();
                if let Some(params) = &template {
                    let mut ordered = vec![(None, None); params.len()];
                    for (slot, item) in actual {
                        if let Some(cell) = ordered.get_mut(slot) {
                            *cell = item;
                        }
                    }
                    return self.apply(callee, None, &ordered, expected);
                }
                let actual: Vec<_> = actual.into_iter().map(|(_, item)| item).collect();
                if let Some((_, result)) = signature {
                    if let Some((base, types)) = self.catalog.imported_results.get(&callee.text) {
                        let mut name = wings_syntax::ast::Name {
                            text: base.clone(),
                            span: callee.span,
                        };
                        if let Err(diagnostic) = self.generics.register(&mut name, types.clone()) {
                            self.diagnostics.push(diagnostic);
                            return None;
                        }
                        return Some(named(&name.text, span));
                    }
                    return result;
                }
                return self.apply(callee, None, &actual, expected);
            }
            StaticCall {
                namespace,
                method,
                arguments,
            } => {
                let actual: Vec<_> = arguments
                    .iter_mut()
                    .map(|value| (None, self.expr(value, scope, None)))
                    .collect();
                if method.text == "$decode" {
                    return Some(named(&namespace.text, span));
                }
                if let Some(entry) = wings_stdlib::constructor(&namespace.text, &method.text) {
                    return builtin(entry.result, None, span);
                }
                return self.apply(namespace, Some(&method.text), &actual, expected);
            }
            Path { namespace, member } => {
                return self.apply(namespace, Some(&member.text), &[], expected);
            }
            NamedStaticCall {
                namespace,
                method,
                fields,
            } => {
                let actual: Vec<_> = fields
                    .iter_mut()
                    .map(|(key, value)| (Some(key.text.as_str()), self.expr(value, scope, None)))
                    .collect();
                return self.apply(namespace, Some(&method.text), &actual, expected);
            }
            Return(Some(value)) => {
                let result = self.result.clone();
                self.expr(value, scope, result.as_ref());
                return None;
            }
            Propagate(value) => {
                let ty = self.expr(value, scope, None)?;
                if let TypeKind::Optional(inner) = ty.kind {
                    return Some(*inner);
                }
                let (_, args) = self.instance(&ty)?;
                return args.first().cloned();
            }
            Negate(value) | Not(value) => return self.expr(value, scope, expected),
            Binary {
                operator,
                left,
                right,
            } => {
                use BinaryOperator::*;
                let lhs = self.expr(left, scope, None);
                let rhs = self.expr(right, scope, None);
                return match operator {
                    And | Or | Equal | NotEqual | Less | Greater | LessEqual | GreaterEqual => {
                        Some(named("bool", span))
                    }
                    Coalesce => rhs.or_else(|| match lhs?.kind {
                        TypeKind::Optional(inner) => Some(*inner),
                        _ => None,
                    }),
                    _ => lhs.or(rhs),
                };
            }
            If {
                condition,
                then_branch,
                else_branch,
            } => {
                self.expr(condition, scope, None);
                let first = self.block(then_branch, scope.clone(), expected);
                let second = self.block(
                    else_branch.as_mut()?,
                    scope.clone(),
                    expected.or(first.as_ref()),
                );
                return first.or(second);
            }
            IfLet {
                pattern,
                value,
                guards,
                then_branch,
                else_branch,
            } => {
                let matched = self.expr(value, scope, None);
                let mut inner = scope.clone();
                self.pattern(pattern, matched.as_ref(), &mut inner);
                for (pattern, guard) in guards {
                    let actual = self.expr(guard, &inner, None);
                    if let Some(pattern) = pattern {
                        self.pattern(pattern, actual.as_ref(), &mut inner);
                    }
                }
                let first = self.block(then_branch, inner, expected);
                let second = self.block(
                    else_branch.as_mut()?,
                    scope.clone(),
                    expected.or(first.as_ref()),
                );
                return first.or(second);
            }
            Match { scrutinee, arms } => {
                let matched = self.expr(scrutinee, scope, None);
                let mut result = None;
                for arm in arms {
                    let mut inner = scope.clone();
                    self.pattern(&mut arm.pattern, matched.as_ref(), &mut inner);
                    if let Some(guard) = &mut arm.guard {
                        self.expr(guard, &inner, None);
                    }
                    result = self
                        .block(&mut arm.body, inner, expected.or(result.as_ref()))
                        .or(result);
                }
                return result;
            }
            Spawn { actor, arguments } => {
                for value in arguments {
                    self.expr(value, scope, None);
                }
                TypeExpr {
                    kind: TypeKind::ActorPid(actor.clone()),
                    span,
                }
            }
            Send {
                target, arguments, ..
            }
            | SendAfter {
                target, arguments, ..
            }
            | Ask {
                target, arguments, ..
            } => {
                self.expr(target, scope, None);
                for value in arguments {
                    self.expr(value, scope, None);
                }
                match &mut expr.kind {
                    Ask {
                        timeout, then_args, ..
                    } => {
                        self.expr(timeout, scope, None);
                        for arg in then_args {
                            self.expr(arg, scope, None);
                        }
                    }
                    SendAfter { delay, .. } => {
                        self.expr(delay, scope, None);
                    }
                    _ => {}
                }
                return None;
            }
            Monitor { target, .. } => return self.expr(target, scope, None),
            HostcallAsync {
                capability,
                payload,
                timeout,
                then_args,
                ..
            } => {
                for value in [capability, payload, timeout] {
                    self.expr(value, scope, None);
                }
                for value in then_args {
                    self.expr(value, scope, None);
                }
                return None;
            }
            _ => return None,
        };
        Some(inferred)
    }
}
