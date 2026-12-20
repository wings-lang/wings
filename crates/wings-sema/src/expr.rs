use super::*;

fn builtin_type(kind: stdlib::Kind) -> Type {
    match kind {
        stdlib::Kind::Str => Type::String,
        stdlib::Kind::Int => Type::Int,
    }
}

impl Checker {
    pub(super) fn tuple_type(&mut self, items: Vec<Type>, span: Span) -> Type {
        if items.iter().any(|ty| {
            ty.contains_request_id()
                || matches!(
                    ty,
                    Type::Null
                        | Type::EmptyList
                        | Type::EmptyMap
                        | Type::Never
                        | Type::Message { .. }
                        | Type::Function { .. }
                )
        }) {
            self.error(
                "T002",
                "tuple elements require concrete non-request types",
                span,
            );
            return Type::Unknown;
        }
        let ty = Type::Tuple(items);
        if !matches!(self.message_nodes(&ty), Some(0..=64)) {
            self.error("T002", "tuple exceeds the record node limit", span);
            return Type::Unknown;
        }
        ty
    }

    pub(super) fn expression(&mut self, expression: &Expr, scope: &HashMap<String, usize>) -> Type {
        if self.expr_depth >= MAX_EXPR_DEPTH {
            self.error(
                "T021",
                "expression nesting exceeds the 64-level analysis limit",
                expression.span,
            );
            return Type::Unknown;
        }
        self.expr_depth += 1;
        let ty = self.expression_inner(expression, scope);
        self.expr_depth -= 1;
        if matches!(ty, Type::Optional(_)) {
            self.optional_expr_types
                .insert((self.source_id(), expression.span), ty.clone());
        }
        if let Type::Map(ref k, ref v) = ty {
            self.map_types.insert(
                (self.source_id(), expression.span),
                (k.as_ref().clone(), v.as_ref().clone()),
            );
        }
        // Branching expressions (`if`, `match`, `if let`, `??`) that join a
        // concrete `Reply<T>` arm with an unconstrained constructor like
        // `Reply::Timeout` need the joined schema at lowering time so every
        // arm can be coerced into one consistent record layout.
        if matches!(&ty, Type::Reply(inner) if !matches!(inner.as_ref(), Type::Unknown)) {
            self.reply_expr_types
                .insert((self.source_id(), expression.span), ty.clone());
        }
        ty
    }

    fn expression_inner(&mut self, expression: &Expr, scope: &HashMap<String, usize>) -> Type {
        match &expression.kind {
            ExprKind::Integer(_) => Type::Int,
            ExprKind::Float(_) => Type::Float,
            ExprKind::String(_) => Type::String,
            ExprKind::InterpolatedString(parts) => {
                for part in parts {
                    if let InterpolatedPart::Expr(inner) = part {
                        let ty = self.expression(inner, scope);
                        if !matches!(
                            ty,
                            Type::String | Type::Int | Type::Float | Type::Bool | Type::Unknown
                        ) {
                            self.error(
                                "T005",
                                format!(
                                    "string interpolation supports str, int, float and bool, found {ty}"
                                ),
                                inner.span,
                            );
                        }
                    }
                }
                Type::String
            }
            ExprKind::Bytes(_) => Type::Bytes,
            ExprKind::Boolean(_) => Type::Bool,
            ExprKind::Unit => Type::Unit,
            ExprKind::Null => Type::Null,
            ExprKind::SelfPid => {
                if !self.effects_allowed && !self.in_supervisor_child_arg {
                    self.error(
                        "T018",
                        "'self' is only supported in handlers",
                        expression.span,
                    );
                }
                // `self` provably addresses the current actor, so it carries
                // the typed pid instead of erasing into bare `pid`.
                Type::ActorPid(self.current_actor.clone())
            }
            ExprKind::Spawn {
                actor: actor_name,
                arguments,
            } => self.check_spawn_expr(actor_name, arguments, expression.span, scope),
            ExprKind::Name(name) => self
                .resolve(name, scope)
                .map_or(Type::Unknown, |symbol| self.symbols[symbol].ty.clone()),
            ExprKind::List { elements, tail } => {
                self.check_list_literal(elements, tail.as_deref(), expression.span, scope)
            }
            ExprKind::Map(entries) => self.check_map_literal(entries, expression.span, scope),
            ExprKind::StructInit { name, base, fields } => {
                let Some((sym, schema)) = self
                    .structs
                    .get(&name.text)
                    .cloned()
                    .filter(|_| self.type_name_visible(&name.text))
                else {
                    self.error("T002", format!("unknown struct '{}'", name.text), name.span);
                    for (_, val) in fields {
                        self.expression(val, scope);
                    }
                    if let Some(b) = base {
                        self.expression(b, scope);
                    }
                    return Type::Unknown;
                };
                self.references.push(Reference {
                    source: self.source_id(),
                    span: name.span,
                    symbol: sym,
                });
                let result_ty = Type::Struct(name.text.clone());
                if let Some(base_expr) = base {
                    let base_ty = self.expression(base_expr, scope);
                    self.require(&base_ty, &result_ty, base_expr.span);
                }
                let mut seen = HashSet::new();
                for (field_name, field_val) in fields {
                    if field_name.span == field_val.span {
                        self.shorthand_spans
                            .insert((field_val.span.start, field_val.span.end));
                    }
                    let val_ty = self.expression(field_val, scope);
                    if !seen.insert(field_name.text.clone()) {
                        self.error(
                            "T004",
                            format!("duplicate field '{}' in struct literal", field_name.text),
                            field_name.span,
                        );
                        continue;
                    }
                    if let Some((_, expected_ty)) =
                        schema.iter().find(|(f, _)| f == &field_name.text)
                    {
                        self.require(&val_ty, expected_ty, field_val.span);
                    } else {
                        self.error(
                            "T019",
                            format!(
                                "unknown field '{}' on struct '{}'",
                                field_name.text, name.text
                            ),
                            field_name.span,
                        );
                    }
                }
                if base.is_none() {
                    for (schema_field, _) in &schema {
                        if !seen.contains(schema_field) {
                            self.error(
                                "T013",
                                format!(
                                    "missing field '{}' in '{}' literal",
                                    schema_field, name.text
                                ),
                                expression.span,
                            );
                        }
                    }
                }
                result_ty
            }
            ExprKind::Field { value, name } => {
                let ty = self.expression(value, scope);
                if let Type::Tuple(ref items) = ty {
                    if let Some(index) = name
                        .text
                        .strip_prefix(&format!("${}_", items.len()))
                        .and_then(|suffix| suffix.parse::<usize>().ok())
                    {
                        if let Some(item) = items.get(index) {
                            return item.clone();
                        }
                    }
                    self.error(
                        "T019",
                        "tuple binding count does not match its arity",
                        name.span,
                    );
                    return Type::Unknown;
                }
                if let Type::Struct(ref struct_name) = ty {
                    if let Some((_, fields)) = self.structs.get(struct_name) {
                        if let Some((_, field_ty)) = fields.iter().find(|(f, _)| f == &name.text) {
                            return field_ty.clone();
                        }
                    }
                }
                if !matches!(ty, Type::Unknown) {
                    self.error("T019", "unknown field or non-struct value", name.span);
                }
                Type::Unknown
            }
            ExprKind::Path { namespace, member } => {
                self.check_path_expr(namespace, member, expression.span)
            }
            ExprKind::StaticCall {
                namespace,
                method,
                arguments,
            } => self.check_static_call_expr(namespace, method, arguments, expression.span, scope),
            ExprKind::NamedStaticCall {
                namespace,
                method,
                fields,
            } => {
                self.check_named_static_call_expr(namespace, method, fields, expression.span, scope)
            }
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => {
                let recv_ty = self.expression(receiver, scope);
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if matches!(recv_ty, Type::Unknown) {
                    return Type::Unknown;
                }
                if let Some(ty) = self.check_map_method(
                    &recv_ty,
                    receiver.span,
                    method,
                    arguments,
                    &arg_types,
                    expression.span,
                ) {
                    return ty;
                }
                let builtin = match recv_ty {
                    Type::String => stdlib::method(stdlib::Kind::Str, &method.text),
                    _ => None,
                };
                let parameters: Vec<Type>;
                let signature: Option<(&[Type], Type)> = if let Some(entry) = builtin {
                    self.builtin_calls
                        .insert((self.source_id(), method.span), entry);
                    parameters = entry.parameters.iter().copied().map(builtin_type).collect();
                    Some((&parameters, builtin_type(entry.result)))
                } else {
                    match (&recv_ty, method.text.as_str()) {
                        (Type::Int, "to_str") => Some((&[], Type::String)),
                        (Type::Int, "to_float") => Some((&[], Type::Float)),
                        (Type::Float, "to_str") => Some((&[], Type::String)),
                        (Type::Float, "to_int") => Some((&[], Type::Int)),
                        (Type::Bool, "to_str") => Some((&[], Type::String)),
                        (Type::Bytes, "len") => Some((&[], Type::Int)),
                        (
                            Type::List(_) | Type::EmptyList | Type::Bytes | Type::String,
                            "is_empty",
                        ) => Some((&[], Type::Bool)),
                        (Type::Bytes, "at") => Some((&[Type::Int], Type::Int)),
                        (Type::Bytes, "set") => Some((&[Type::Int, Type::Int], Type::Bytes)),
                        (Type::Bytes, "i64_at") => Some((&[Type::Int], Type::Int)),
                        (Type::Bytes, "set_i64") => Some((&[Type::Int, Type::Int], Type::Bytes)),
                        (Type::Bytes, "slice") => Some((&[Type::Int, Type::Int], Type::Bytes)),
                        (Type::Bytes, "to_str") => Some((&[], Type::String)),
                        (Type::String, "at") => Some((&[Type::Int], Type::Int)),
                        (Type::String, "slice") => Some((&[Type::Int, Type::Int], Type::String)),
                        (Type::String, "bytes") => Some((&[], Type::Bytes)),
                        (Type::Json, "len") => Some((&[], Type::Int)),
                        (Type::Json, "kind") => Some((&[], Type::Int)),
                        (Type::Json, "get") => {
                            Some((&[Type::String], Type::Optional(Box::new(Type::Json))))
                        }
                        (Type::Json, "at") => {
                            Some((&[Type::Int], Type::Optional(Box::new(Type::Json))))
                        }
                        (Type::Json, "as_str") => {
                            Some((&[], Type::Optional(Box::new(Type::String))))
                        }
                        (Type::Json, "as_int") => Some((&[], Type::Optional(Box::new(Type::Int)))),
                        (Type::Json, "as_float") => {
                            Some((&[], Type::Optional(Box::new(Type::Float))))
                        }
                        (Type::Json, "as_bool") => {
                            Some((&[], Type::Optional(Box::new(Type::Bool))))
                        }
                        (Type::Json, "render") => Some((&[], Type::String)),
                        (Type::Json, "set") => Some((&[Type::String, Type::Json], Type::Json)),
                        (Type::Json, "push") => Some((&[Type::Json], Type::Json)),
                        (Type::Json, "keys") => Some((&[], Type::List(Box::new(Type::String)))),
                        (Type::ActorPid(_), "stop")
                            if matches!(receiver.kind, ExprKind::SelfPid) =>
                        {
                            if !self.effects_allowed || !self.in_one_way_handler {
                                self.error(
                                    "T018",
                                    "'self.stop()' requires a handler without a reply",
                                    expression.span,
                                );
                            }
                            Some((&[], Type::Unit))
                        }
                        (Type::RequestId, "cancel") => {
                            if !self.effects_allowed {
                                self.error(
                                    "T018",
                                    "'cancel()' is only supported in handlers",
                                    expression.span,
                                );
                            }
                            Some((&[], Type::Unit))
                        }
                        _ => None,
                    }
                };
                let Some((expected_args, ret_ty)) = signature else {
                    self.error(
                        "T012",
                        format!("unknown method '{}' on type {recv_ty}", method.text),
                        method.span,
                    );
                    return Type::Unknown;
                };
                if arguments.len() != expected_args.len() {
                    self.error(
                        "T013",
                        format!(
                            "method '{}' expects {} argument(s), found {}",
                            method.text,
                            expected_args.len(),
                            arguments.len()
                        ),
                        expression.span,
                    );
                }
                for ((actual, expected), arg) in arg_types.iter().zip(expected_args).zip(arguments)
                {
                    self.require(actual, expected, arg.span);
                }
                ret_ty
            }
            ExprKind::Send { .. }
            | ExprKind::SendAfter { .. }
            | ExprKind::Monitor { .. }
            | ExprKind::Ask { .. }
            | ExprKind::HostcallAsync { .. } => self.check_effect_expr(expression, scope),
            ExprKind::Call { callee, arguments } => {
                if !crate::types::is_builtin_callable(&callee.text)
                    && scope.contains_key(&callee.text)
                {
                    for argument in arguments {
                        self.expression(argument, scope);
                    }
                    self.error("T012", "local/state bindings are not callable", callee.span);
                    return Type::Unknown;
                }
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();

                if let Some((sym, schema)) = self
                    .structs
                    .get(&callee.text)
                    .cloned()
                    .filter(|_| self.type_name_visible(&callee.text))
                {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: callee.span,
                        symbol: sym,
                    });
                    if arguments.len() != schema.len() {
                        self.error(
                            "T013",
                            format!(
                                "struct '{}' expects {} field(s), found {}",
                                callee.text,
                                schema.len(),
                                arguments.len()
                            ),
                            expression.span,
                        );
                    }
                    for ((actual, (_, expected)), arg) in
                        arg_types.iter().zip(&schema).zip(arguments)
                    {
                        self.require(actual, expected, arg.span);
                    }
                    return Type::Struct(callee.text.clone());
                }

                if let Some(&(sym, fn_idx)) = self.functions.get(&callee.text) {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: callee.span,
                        symbol: sym,
                    });
                    self.current_call_targets.push(fn_idx);
                    let Type::Function { parameters, result } = self.symbols[sym].ty.clone() else {
                        return Type::Unknown;
                    };
                    if arguments.len() != parameters.len() {
                        self.error(
                            "T013",
                            format!(
                                "{} expects {} argument(s), found {}",
                                callee.text,
                                parameters.len(),
                                arguments.len()
                            ),
                            expression.span,
                        );
                    }
                    for ((actual, (_, expected)), arg) in
                        arg_types.iter().zip(&parameters).zip(arguments)
                    {
                        self.require(actual, expected, arg.span);
                    }
                    return *result;
                }

                match callee.text.as_str() {
                    "gc" => {
                        if !arguments.is_empty() {
                            self.error("T013", "gc() takes no arguments", expression.span);
                        }
                        Type::Unit
                    }
                    "fail" => {
                        if arguments.len() > 1 {
                            self.error(
                                "T013",
                                format!(
                                    "fail expects 0 or 1 argument(s), found {}",
                                    arguments.len()
                                ),
                                expression.span,
                            );
                        } else if let Some(arg) = arguments.first() {
                            self.require(&arg_types[0], &Type::String, arg.span);
                        }
                        Type::Never
                    }
                    "hostcall" => {
                        if !self.effects_allowed {
                            self.error(
                                "T018",
                                "'hostcall(...)' is only supported in handlers",
                                expression.span,
                            );
                        }
                        if arguments.len() != 3 {
                            self.error(
                                "T013",
                                format!(
                                    "hostcall expects 3 argument(s), found {}",
                                    arguments.len()
                                ),
                                expression.span,
                            );
                        } else {
                            self.require(&arg_types[0], &Type::String, arguments[0].span);
                            self.host_requirement(&arguments[0], false);
                            self.require(&arg_types[1], &Type::Bytes, arguments[1].span);
                            self.require(&arg_types[2], &Type::Int, arguments[2].span);
                        }
                        Type::Bytes
                    }
                    _ => {
                        self.error(
                            "T012",
                            format!("unknown function '{}'", callee.text),
                            callee.span,
                        );
                        Type::Unknown
                    }
                }
            }
            ExprKind::If { .. } | ExprKind::IfLet { .. } => self.check_if_chain(expression, scope),
            ExprKind::Match { scrutinee, arms } => {
                self.check_match(scrutinee, arms, expression.span, scope)
            }
            ExprKind::Return(value) => {
                self.check_return_expr(value.as_deref(), expression.span, scope)
            }
            ExprKind::Break => self.check_loop_jump("break", expression.span),
            ExprKind::Continue => self.check_loop_jump("continue", expression.span),
            ExprKind::Negate(value) => {
                let actual = self.expression(value, scope);
                if actual == Type::Float {
                    Type::Float
                } else {
                    self.require(&actual, &Type::Int, value.span);
                    Type::Int
                }
            }
            ExprKind::Not(value) => {
                let actual = self.expression(value, scope);
                self.require(&actual, &Type::Bool, value.span);
                Type::Bool
            }
            ExprKind::Binary { .. } => self.check_binary_chain(expression, scope),
            ExprKind::Error => Type::Unknown,
        }
    }
}
