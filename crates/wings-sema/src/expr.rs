use super::*;

const MAX_EXPR_DEPTH: usize = 64;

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
            ExprKind::Slice {
                receiver,
                start,
                end,
            } => {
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
                        self.error(
                            "T005",
                            "range slice requires 'bytes' or 'str'",
                            expression.span,
                        );
                        Type::Unknown
                    }
                }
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
            ExprKind::Closure { .. } => {
                self.error(
                    "T005",
                    "closures can only be passed directly to synchronous collection operations",
                    expression.span,
                );
                Type::Unknown
            }
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => {
                let recv_ty = self.expression(receiver, scope);
                let entry = builtins::receiver_kind(&recv_ty)
                    .and_then(|kind| stdlib::method(kind, &method.text));
                if let Some(entry) =
                    entry.filter(|entry| matches!(entry.lowering, stdlib::Lowering::Collection(_)))
                {
                    self.builtin_calls
                        .insert((self.source_id(), method.span), entry);
                    return self.collection(&recv_ty, entry, arguments, scope, expression.span);
                }
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if matches!(recv_ty, Type::Unknown) {
                    return Type::Unknown;
                }
                let lookup = if method.text == "$index_set" {
                    if !matches!(recv_ty, Type::Map(..)) {
                        self.error(
                            "T005",
                            "subscript assignment requires a Map variable or state",
                            method.span,
                        );
                        return Type::Unknown;
                    }
                    "set"
                } else if method.text == "$index" {
                    match (&recv_ty, arg_types.as_slice()) {
                        (Type::Map(..), [_]) | (Type::Json, [Type::String]) => "get",
                        (Type::Json, [_]) => "at",
                        (Type::List(inner), [key]) => {
                            self.require(key, &Type::Int, arguments[0].span);
                            if matches!(inner.as_ref(), Type::Optional(_)) {
                                return inner.as_ref().clone();
                            }
                            return Type::Optional(inner.clone());
                        }
                        _ => {
                            self.error(
                                "T005",
                                "subscript requires a typed list, map or json",
                                expression.span,
                            );
                            return Type::Unknown;
                        }
                    }
                } else {
                    &method.text
                };
                if let Some(entry) = entry.or_else(|| {
                    builtins::receiver_kind(&recv_ty).and_then(|kind| stdlib::method(kind, lookup))
                }) {
                    return self.check_builtin(
                        entry,
                        Some((&recv_ty, receiver.span)),
                        method,
                        arguments,
                        &arg_types,
                        expression.span,
                    );
                }
                let signature: Option<(&[Type], Type)> = match (&recv_ty, method.text.as_str()) {
                    (Type::ActorPid(_), "stop") if matches!(receiver.kind, ExprKind::SelfPid) => {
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
                let function = self.functions.get(&callee.text).copied();
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| {
                        if let (Some((symbol, _)), ExprKind::Argument { label, slot, value }) =
                            (function, &arg.kind)
                        {
                            if *slot != usize::MAX {
                                if let Some(name) = label {
                                    if let Some(&symbol) =
                                        self.function_scopes[&symbol].get(&name.text)
                                    {
                                        self.references.push(Reference {
                                            source: self.source_id(),
                                            span: name.span,
                                            symbol,
                                        });
                                    }
                                }
                                return self.expression(value, scope);
                            }
                        }
                        self.expression(arg, scope)
                    })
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
                    for (index, (actual, arg)) in arg_types.iter().zip(arguments).enumerate() {
                        let index = match &arg.kind {
                            ExprKind::Argument { slot, .. } => *slot,
                            _ => index,
                        };
                        if let Some((_, expected)) = parameters.get(index) {
                            self.require(actual, expected, arg.span);
                        }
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
            ExprKind::Propagate(value) => {
                let operand = self.expression(value, scope);
                self.check_propagation(&operand, expression.span)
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
            ExprKind::Argument { .. } => {
                self.error(
                    "T013",
                    "named arguments require a concrete function",
                    expression.span,
                );
                Type::Unknown
            }
            ExprKind::Error => Type::Unknown,
        }
    }
}
