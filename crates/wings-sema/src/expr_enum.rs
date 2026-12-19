use super::*;

impl Checker {
    pub(super) fn check_path_expr(&mut self, namespace: &Name, member: &Name, span: Span) -> Type {
        if let Some(ty) = self.check_builtin_enum_path(namespace, member, span) {
            return ty;
        }
        if let Some(entry) = self
            .enums
            .get(&namespace.text)
            .cloned()
            .filter(|_| self.type_name_visible(&namespace.text))
        {
            self.references.push(Reference {
                source: self.source_id(),
                span: namespace.span,
                symbol: entry.symbol,
            });
            if let Some(&vsym) = entry.variant_symbols.get(&member.text) {
                self.references.push(Reference {
                    source: self.source_id(),
                    span: member.span,
                    symbol: vsym,
                });
            }
            if let Some(variant) = entry.variants.iter().find(|v| v.name == member.text) {
                match &variant.fields {
                    EnumVariantFieldsSchema::Unit => {}
                    EnumVariantFieldsSchema::Tuple(types) => {
                        self.error(
                            "T013",
                            format!(
                                "enum variant '{}::{}' expects {} argument(s)",
                                namespace.text,
                                member.text,
                                types.len()
                            ),
                            span,
                        );
                    }
                    EnumVariantFieldsSchema::Named(fields) => {
                        self.error(
                            "T013",
                            format!(
                                "enum variant '{}::{}' expects {} field(s)",
                                namespace.text,
                                member.text,
                                fields.len()
                            ),
                            span,
                        );
                    }
                }
                Type::Enum(namespace.text.clone())
            } else {
                self.error(
                    "T012",
                    format!(
                        "unknown variant '{}' on enum '{}'",
                        member.text, namespace.text
                    ),
                    member.span,
                );
                Type::Enum(namespace.text.clone())
            }
        } else {
            self.error(
                "T012",
                format!("unknown enum '{}'", namespace.text),
                namespace.span,
            );
            Type::Unknown
        }
    }

    pub(super) fn check_static_call_expr(
        &mut self,
        namespace: &Name,
        method: &Name,
        arguments: &[Expr],
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let arg_types: Vec<Type> = arguments
            .iter()
            .map(|arg| self.expression(arg, scope))
            .collect();
        if method.text == "$tuple" {
            return self.tuple_type(arg_types, span);
        }
        if let Some(ty) =
            self.check_builtin_enum_call(namespace, method, arguments, &arg_types, span)
        {
            return ty;
        }
        if let Some(entry) = self
            .enums
            .get(&namespace.text)
            .cloned()
            .filter(|_| self.type_name_visible(&namespace.text))
        {
            self.references.push(Reference {
                source: self.source_id(),
                span: namespace.span,
                symbol: entry.symbol,
            });
            if let Some(&vsym) = entry.variant_symbols.get(&method.text) {
                self.references.push(Reference {
                    source: self.source_id(),
                    span: method.span,
                    symbol: vsym,
                });
            }
            if let Some(variant) = entry.variants.iter().find(|v| v.name == method.text) {
                match &variant.fields {
                    EnumVariantFieldsSchema::Unit => {
                        self.error(
                            "T013",
                            format!(
                                "unit enum variant '{}::{}' takes no arguments",
                                namespace.text, method.text
                            ),
                            span,
                        );
                    }
                    EnumVariantFieldsSchema::Tuple(expected_types) => {
                        if arguments.len() != expected_types.len() {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant '{}::{}' expects {} argument(s), found {}",
                                    namespace.text,
                                    method.text,
                                    expected_types.len(),
                                    arguments.len()
                                ),
                                span,
                            );
                        }
                        for ((actual, expected), arg) in
                            arg_types.iter().zip(expected_types).zip(arguments)
                        {
                            self.require(actual, expected, arg.span);
                        }
                    }
                    EnumVariantFieldsSchema::Named(expected_fields) => {
                        if arguments.len() != expected_fields.len() {
                            self.error(
                                "T013",
                                format!(
                                    "enum variant '{}::{}' expects {} argument(s), found {}",
                                    namespace.text,
                                    method.text,
                                    expected_fields.len(),
                                    arguments.len()
                                ),
                                span,
                            );
                        }
                        for ((actual, (_, expected)), arg) in
                            arg_types.iter().zip(expected_fields).zip(arguments)
                        {
                            self.require(actual, expected, arg.span);
                        }
                    }
                }
            } else {
                self.error(
                    "T012",
                    format!(
                        "unknown variant '{}' on enum '{}'",
                        method.text, namespace.text
                    ),
                    method.span,
                );
            }
            return Type::Enum(namespace.text.clone());
        }
        match (namespace.text.as_str(), method.text.as_str()) {
            ("bytes", "fill") => {
                if arguments.len() != 2 {
                    self.error(
                        "T013",
                        format!(
                            "bytes::fill expects 2 arguments (len, byte), found {}",
                            arguments.len()
                        ),
                        span,
                    );
                }
                for (ty, arg) in arg_types.iter().zip(arguments) {
                    self.require(ty, &Type::Int, arg.span);
                }
                Type::Bytes
            }
            ("json", method_name) => {
                if method_name == "$value" {
                    if !matches!(
                        arg_types.as_slice(),
                        [Type::Json
                            | Type::Bool
                            | Type::Int
                            | Type::Float
                            | Type::String
                            | Type::Unknown]
                    ) {
                        self.error("T005", "expected a JSON value or scalar", span);
                    }
                    return Type::Json;
                }
                let signature: Option<(&[Type], Type, &str)> = match method_name {
                    "parse" => Some((
                        &[Type::String],
                        Type::Optional(Box::new(Type::Json)),
                        "json::parse expects 1 argument (text)",
                    )),
                    "null" => Some((&[], Type::Json, "json::null expects no arguments")),
                    "bool" => Some((
                        &[Type::Bool],
                        Type::Json,
                        "json::bool expects 1 argument (value)",
                    )),
                    "int" => Some((
                        &[Type::Int],
                        Type::Json,
                        "json::int expects 1 argument (value)",
                    )),
                    "float" => Some((
                        &[Type::Float],
                        Type::Json,
                        "json::float expects 1 argument (value)",
                    )),
                    "str" => Some((
                        &[Type::String],
                        Type::Json,
                        "json::str expects 1 argument (content)",
                    )),
                    "array" => Some((
                        &[Type::List(Box::new(Type::Json))],
                        Type::Json,
                        "json::array expects 1 argument (items)",
                    )),
                    "object" => Some((&[], Type::Json, "json::object expects no arguments")),
                    _ => None,
                };
                let Some((expected, result, arity_message)) = signature else {
                    self.error(
                        "T012",
                        format!("unknown static function 'json::{method_name}'"),
                        span,
                    );
                    return Type::Unknown;
                };
                if arguments.len() != expected.len() {
                    self.error(
                        "T013",
                        format!("{arity_message}, found {}", arguments.len()),
                        span,
                    );
                }
                for ((actual, expected_ty), arg) in arg_types.iter().zip(expected).zip(arguments) {
                    self.require(actual, expected_ty, arg.span);
                }
                result
            }
            _ => {
                self.error(
                    "T012",
                    format!(
                        "unknown static function '{}::{}'",
                        namespace.text, method.text
                    ),
                    span,
                );
                Type::Unknown
            }
        }
    }

    pub(super) fn check_named_static_call_expr(
        &mut self,
        namespace: &Name,
        method: &Name,
        fields: &[(Name, Expr)],
        span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let mut evaluated = Vec::with_capacity(fields.len());
        for (field_name, value) in fields {
            if field_name.span == value.span {
                self.shorthand_spans
                    .insert((field_name.span.start, field_name.span.end));
            }
            evaluated.push((field_name, value.span, self.expression(value, scope)));
        }
        if matches!(method.text.as_str(), "$object" | "$pack") {
            if fields.len() > 16 {
                self.error("T013", "at most 16 fields or byte segments", span);
            }
            let object = method.text == "$object";
            let mut seen = HashSet::new();
            for (name, location, ty) in evaluated {
                let expected = if object {
                    if !seen.insert(&name.text) {
                        self.error("T004", "duplicate JSON field", name.span);
                    }
                    Type::Json
                } else {
                    match name.text.as_str() {
                        "u8" | "i64be" => Type::Int,
                        "bytes" => Type::Bytes,
                        _ => {
                            self.error("T005", "expected u8, i64be or bytes", name.span);
                            Type::Unknown
                        }
                    }
                };
                self.require(&ty, &expected, location);
            }
            return if object { Type::Json } else { Type::Bytes };
        }
        if let Some(entry) = self
            .enums
            .get(&namespace.text)
            .cloned()
            .filter(|_| self.type_name_visible(&namespace.text))
        {
            self.references.push(Reference {
                source: self.source_id(),
                span: namespace.span,
                symbol: entry.symbol,
            });
            if let Some(&vsym) = entry.variant_symbols.get(&method.text) {
                self.references.push(Reference {
                    source: self.source_id(),
                    span: method.span,
                    symbol: vsym,
                });
            }
            if let Some(variant) = entry.variants.iter().find(|v| v.name == method.text) {
                match &variant.fields {
                    EnumVariantFieldsSchema::Named(expected_fields) => {
                        let mut seen = HashSet::new();
                        for (field_name, value_span, actual) in evaluated {
                            if !seen.insert(field_name.text.clone()) {
                                self.error(
                                    "T004",
                                    format!("duplicate variant field '{}'", field_name.text),
                                    field_name.span,
                                );
                            }
                            if let Some((_, expected)) = expected_fields
                                .iter()
                                .find(|(name, _)| name == &field_name.text)
                            {
                                self.require(&actual, expected, value_span);
                            } else {
                                self.error(
                                    "T019",
                                    format!(
                                        "unknown field '{}' on variant '{}::{}'",
                                        field_name.text, namespace.text, method.text
                                    ),
                                    field_name.span,
                                );
                            }
                        }
                        for (expected_name, _) in expected_fields {
                            if !seen.contains(expected_name) {
                                self.error(
                                    "T019",
                                    format!(
                                        "missing field '{}' in '{}::{}'",
                                        expected_name, namespace.text, method.text
                                    ),
                                    span,
                                );
                            }
                        }
                    }
                    _ => {
                        self.error(
                            "T013",
                            format!(
                                "enum variant '{}::{}' does not have named fields",
                                namespace.text, method.text
                            ),
                            span,
                        );
                    }
                }
            } else {
                self.error(
                    "T012",
                    format!(
                        "unknown variant '{}' on enum '{}'",
                        method.text, namespace.text
                    ),
                    method.span,
                );
            }
            Type::Enum(namespace.text.clone())
        } else {
            self.error(
                "T012",
                format!("unknown enum '{}'", namespace.text),
                namespace.span,
            );
            Type::Unknown
        }
    }

    pub(super) fn check_if_chain(
        &mut self,
        expression: &Expr,
        scope: &HashMap<String, usize>,
    ) -> Type {
        let mut current = expression;
        let mut branch_types: Vec<(Type, Span)> = Vec::new();
        loop {
            let (then_branch, else_branch, then_type) = match &current.kind {
                ExprKind::If {
                    condition,
                    then_branch,
                    else_branch,
                } => {
                    let cond_ty = self.expression(condition, scope);
                    self.require(&cond_ty, &Type::Bool, condition.span);
                    let ty = self.block(then_branch, &mut scope.clone());
                    (then_branch, else_branch, ty)
                }
                ExprKind::IfLet {
                    pattern,
                    value,
                    then_branch,
                    else_branch,
                } => {
                    let val_ty = self.expression(value, scope);
                    if matches!(pattern.as_ref(), MatchPattern::Binding(_))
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
                    let mut then_scope = scope.clone();
                    let mut seen_bindings = HashSet::new();
                    self.check_pattern(
                        pattern,
                        &val_ty,
                        then_branch.span,
                        true,
                        &mut seen_bindings,
                        &mut then_scope,
                    );
                    let ty = self.block(then_branch, &mut then_scope);
                    (then_branch, else_branch, ty)
                }
                _ => unreachable!(),
            };
            branch_types.push((then_type, then_branch.span));
            let Some(else_block) = else_branch else {
                for (ty, span) in branch_types {
                    self.require(&ty, &Type::Unit, span);
                }
                return Type::Unit;
            };
            if let Some(next_if) = else_block.sole_if_expression() {
                current = next_if;
                continue;
            }
            let mut acc = self.block(else_block, &mut scope.clone());
            let mut acc_span = else_block.span;
            for (ty, span) in branch_types.into_iter().rev() {
                acc = self.join_branch_types(&ty, &acc, acc_span);
                acc_span = span;
            }
            return acc;
        }
    }
}
