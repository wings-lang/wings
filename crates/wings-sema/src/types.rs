use super::*;

pub const BUILTIN_TYPES: &[(&str, Type)] = &[
    ("int", Type::Int),
    ("duration", Type::Duration),
    ("size", Type::Size),
    ("float", Type::Float),
    ("bool", Type::Bool),
    ("str", Type::String),
    ("bytes", Type::Bytes),
    ("json", Type::Json),
    ("pid", Type::Pid),
    ("req", Type::RequestId),
    ("timer", Type::Timer),
    ("mon", Type::Monitor),
    ("ExitReason", Type::ExitReason),
];

pub(super) fn builtin_type(name: &str) -> Option<Type> {
    if name == "Reply" {
        return Some(Type::Reply(Box::new(Type::Unknown)));
    }
    if name == "ReplyTo" {
        return Some(Type::ReplyTo(Box::new(Type::Unknown)));
    }
    if name == "Submit" {
        return Some(Type::Submit(Box::new(Type::Unknown)));
    }
    BUILTIN_TYPES
        .iter()
        .find(|(spelling, _)| *spelling == name)
        .map(|(_, ty)| ty.clone())
}

pub(crate) fn check_static_function_depths(edges: &[Vec<usize>]) -> Vec<usize> {
    let weights = vec![1usize; edges.len()];
    wings_analysis::calls::acyclic_chain_costs(edges, &weights)
}

pub(crate) fn is_builtin_callable(name: &str) -> bool {
    matches!(
        name,
        "gc" | "fail"
            | "send_after"
            | "hostcall"
            | "hostcall_async"
            | "native_async"
            | "defer_reply"
    )
}

impl Checker {
    pub(super) fn set_type_context(&mut self, local: bool) {
        self.enforce_type_names = local && self.visibility.is_some();
    }

    pub(super) fn type_name_visible(&self, name: &str) -> bool {
        !self.enforce_type_names
            || !self
                .visibility
                .as_ref()
                .is_some_and(|visibility| visibility.layout_only_names.contains(name))
    }

    pub(super) fn error(&mut self, code: &'static str, message: impl Into<String>, span: Span) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            let mut diagnostic = Diagnostic::error(code, message, span);
            diagnostic.source = self.current_source;
            self.diagnostics.push(diagnostic);
        }
    }

    pub(super) fn warn(&mut self, code: &'static str, message: impl Into<String>, span: Span) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            let mut diagnostic = Diagnostic::warning(code, message, span);
            diagnostic.source = self.current_source;
            self.diagnostics.push(diagnostic);
        }
    }

    pub(super) fn register_struct_decl(
        &mut self,
        decl: &wings_syntax::ast::StructDecl,
        scope_span: Span,
    ) {
        if !decl.name.text.is_empty() && !is_pascal_case(&decl.name.text) {
            self.error("T020", "struct names must use PascalCase", decl.name.span);
        }
        if self.structs.contains_key(&decl.name.text)
            || self.enums.contains_key(&decl.name.text)
            || self.pending_type_aliases.contains_key(&decl.name.text)
            || self.actor_symbols.contains_key(&decl.name.text)
            || builtin_type(&decl.name.text).is_some()
        {
            self.error(
                "T004",
                format!("duplicate or reserved struct name '{}'", decl.name.text),
                decl.name.span,
            );
            return;
        }
        if decl.fields.len() > MAX_RECORD_FIELDS {
            self.error(
                "T019",
                format!("struct field count exceeds {MAX_RECORD_FIELDS}"),
                decl.span,
            );
        }
        let mut field_names = HashSet::new();
        let mut fields = Vec::new();
        for field in &decl.fields {
            if !field.name.text.is_empty() && !is_snake_case(&field.name.text) {
                self.error(
                    "T020",
                    "struct field names must use snake_case",
                    field.name.span,
                );
            }
            if !field_names.insert(field.name.text.clone()) {
                self.error("T004", "duplicate struct field", field.name.span);
            }
            let ty = self.resolve_type(&field.ty);
            if ty.contains_request_id() {
                self.error(
                    "T019",
                    "request capabilities (req) cannot be stored in struct fields",
                    field.ty.span,
                );
            }
            if ty.contains_function() {
                self.error(
                    "T019",
                    "function values cannot be stored in struct fields",
                    field.ty.span,
                );
            }
            fields.push((field.name.text.clone(), ty));
        }
        let sym = self.symbols.len();
        self.symbols.push(Symbol {
            source: self.source_id(),
            name: decl.name.text.clone(),
            kind: SymbolKind::Struct,
            ty: Type::Struct(decl.name.text.clone()),
            span: decl.name.span,
            scope: scope_span,
        });
        self.structs.insert(decl.name.text.clone(), (sym, fields));
    }

    pub(super) fn resolve_type(&mut self, ty_expr: &TypeExpr) -> Type {
        self.resolve_type_at(ty_expr, 0)
    }

    pub(super) fn resolve_type_at(&mut self, ty_expr: &TypeExpr, depth: usize) -> Type {
        if depth >= 128 {
            self.error(
                "T002",
                "type nesting exceeds the 128-level semantic limit",
                ty_expr.span,
            );
            return Type::Unknown;
        }
        match &ty_expr.kind {
            TypeKind::Unit => Type::Unit,
            TypeKind::Tuple(items) => {
                let items: Vec<Type> = items
                    .iter()
                    .map(|item| self.resolve_type_at(item, depth + 1))
                    .collect();
                if items.iter().any(|t| self.type_contains_service_pid(t)) {
                    self.error(
                        "T002",
                        "service pids cannot be stored in tuples",
                        ty_expr.span,
                    );
                    Type::Unknown
                } else {
                    self.tuple_type(items, ty_expr.span)
                }
            }
            TypeKind::List(inner) => {
                let elem = self.resolve_type_at(inner, depth + 1);
                if elem.contains_function()
                    || self.type_contains_service_pid(&elem)
                    || matches!(elem, Type::Never)
                {
                    self.error(
                        "T002",
                        format!("type '{elem}' cannot be stored in a list"),
                        ty_expr.span,
                    );
                    Type::Unknown
                } else {
                    Type::List(Box::new(elem))
                }
            }
            TypeKind::Map(key_expr, val_expr) => {
                let key = self.resolve_type_at(key_expr, depth + 1);
                let val = self.resolve_type_at(val_expr, depth + 1);
                if self.type_contains_service_pid(&key) {
                    self.error(
                        "T002",
                        "service pids cannot be used as map keys",
                        ty_expr.span,
                    );
                    Type::Unknown
                } else if self.validate_map_key_value(&key, &val, ty_expr.span) {
                    Type::Map(Box::new(key), Box::new(val))
                } else {
                    Type::Unknown
                }
            }
            TypeKind::Function { parameters, result } => {
                let parameters: Vec<(String, Type)> = parameters
                    .iter()
                    .map(|parameter| ("_".to_string(), self.resolve_type_at(parameter, depth + 1)))
                    .collect();
                let result = self.resolve_type_at(result, depth + 1);
                if parameters.iter().any(|(_, ty)| ty.contains_function())
                    || result.contains_function()
                {
                    self.error(
                        "T002",
                        "function types cannot contain function parameters or results",
                        ty_expr.span,
                    );
                    return Type::Unknown;
                }
                Type::Function {
                    parameters,
                    result: Box::new(result),
                }
            }
            TypeKind::ActorPid(actor_name) => self.resolve_pid_type(actor_name),
            TypeKind::Named(name) => {
                if name.text.is_empty() {
                    Type::Unknown
                } else if let Some(ty) = builtin_type(&name.text) {
                    ty
                } else if let Some(&(sym, _)) = self
                    .structs
                    .get(&name.text)
                    .filter(|_| self.type_name_visible(&name.text))
                {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: name.span,
                        symbol: sym,
                    });
                    Type::Struct(name.text.clone())
                } else if let Some(entry) = self
                    .enums
                    .get(&name.text)
                    .filter(|_| self.type_name_visible(&name.text))
                {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: name.span,
                        symbol: entry.symbol,
                    });
                    Type::Enum(name.text.clone())
                } else if self.pending_type_aliases.contains_key(&name.text)
                    && self.type_name_visible(&name.text)
                {
                    if let Some((sym, resolved)) =
                        self.resolve_type_alias_by_name(&name.text, depth)
                    {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: name.span,
                            symbol: sym,
                        });
                        resolved
                    } else {
                        Type::Unknown
                    }
                } else {
                    self.error(
                        "T002",
                        format!(
                            "unknown type '{}'; built-in types are int, float, bool, (), str, bytes, json, [T], map<K, V>, pid and req",
                            name.text
                        ),
                        name.span,
                    );
                    Type::Unknown
                }
            }
            TypeKind::Reply(inner_expr) => {
                let inner = self.resolve_type_at(inner_expr, depth + 1);
                if inner.contains_request_id()
                    || inner.contains_function()
                    || inner.contains_service_pid()
                    || matches!(inner, Type::Never)
                {
                    self.error(
                        "T002",
                        format!("type '{inner}' cannot be inside Reply<T>"),
                        ty_expr.span,
                    );
                    Type::Unknown
                } else {
                    Type::Reply(Box::new(inner))
                }
            }
            TypeKind::ReplyTo(inner_expr) => {
                let inner = self.resolve_type_at(inner_expr, depth + 1);
                if inner.contains_request_id()
                    || inner.contains_function()
                    || inner.contains_service_pid()
                    || matches!(inner, Type::Never)
                {
                    self.error(
                        "T002",
                        format!("type '{inner}' cannot be inside ReplyTo<T>"),
                        ty_expr.span,
                    );
                    Type::Unknown
                } else {
                    Type::ReplyTo(Box::new(inner))
                }
            }
            TypeKind::Submit(inner_expr) => {
                let inner = self.resolve_type_at(inner_expr, depth + 1);
                if inner.contains_function()
                    || inner.contains_service_pid()
                    || matches!(inner, Type::Never)
                {
                    self.error(
                        "T002",
                        format!("type '{inner}' cannot be inside Submit<T>"),
                        ty_expr.span,
                    );
                    Type::Unknown
                } else {
                    Type::Submit(Box::new(inner))
                }
            }
            TypeKind::Optional(inner_expr) => {
                let inner = self.resolve_type_at(inner_expr, depth + 1);
                match inner {
                    Type::Optional(_) => {
                        self.error(
                            "T002",
                            "nested optional types 'T??' are not supported",
                            ty_expr.span,
                        );
                        Type::Unknown
                    }
                    Type::Unit | Type::Never => {
                        self.error(
                            "T002",
                            format!("type '{inner}' cannot be optional"),
                            ty_expr.span,
                        );
                        Type::Unknown
                    }
                    Type::Unknown => Type::Unknown,
                    other if other.contains_function() => {
                        self.error(
                            "T002",
                            format!("type '{other}' cannot be optional"),
                            ty_expr.span,
                        );
                        Type::Unknown
                    }
                    other => Type::Optional(Box::new(other)),
                }
            }
            TypeKind::Error => Type::Unknown,
        }
    }

    pub(super) fn bind(
        &mut self,
        name: &Name,
        kind: SymbolKind,
        ty: Type,
        scope_span: Span,
        scope: &mut HashMap<String, usize>,
    ) {
        if name.text.is_empty() || name.text == "_" {
            return;
        }
        if scope.contains_key(&name.text) {
            self.error("T004", format!("duplicate name '{}'", name.text), name.span);
            return;
        }
        scope.insert(name.text.clone(), self.symbols.len());
        self.symbols.push(Symbol {
            source: self.source_id(),
            name: name.text.clone(),
            kind,
            ty,
            span: name.span,
            scope: scope_span,
        });
    }

    pub(super) fn resolve(&mut self, name: &Name, scope: &HashMap<String, usize>) -> Option<usize> {
        if let Some(&symbol) = scope.get(&name.text) {
            self.references.push(Reference {
                source: self.source_id(),
                span: name.span,
                symbol,
            });
            Some(symbol)
        } else if let Some(&symbol) = self
            .const_symbols
            .get(&name.text)
            .filter(|_| self.type_name_visible(&name.text))
        {
            self.references.push(Reference {
                source: self.source_id(),
                span: name.span,
                symbol,
            });
            Some(symbol)
        } else {
            self.error("T006", format!("unknown name '{}'", name.text), name.span);
            None
        }
    }

    pub(super) fn types_compatible(&self, actual: &Type, expected: &Type) -> bool {
        self.types_compatible_inner(actual, expected, true)
    }

    fn types_compatible_inner(
        &self,
        actual: &Type,
        expected: &Type,
        allow_service_coercion: bool,
    ) -> bool {
        if matches!(actual, Type::Unknown | Type::Never) || matches!(expected, Type::Unknown) {
            return true;
        }
        if actual == expected {
            return true;
        }
        match (actual, expected) {
            (Type::ActorPid(_), Type::Pid) => true,
            (Type::ActorPid(concrete), Type::ServicePid(service)) if allow_service_coercion => {
                self.actor_implements_service(concrete, service)
            }
            (Type::Timer | Type::Monitor, Type::Unit) => true,
            (Type::Null, Type::Optional(_)) => true,
            (Type::EmptyList, Type::List(_)) => true,
            (Type::EmptyMap, Type::Map(_, _)) => true,
            (Type::Map(k1, v1), Type::Map(k2, v2)) => {
                self.types_compatible_inner(k1, k2, false)
                    && self.types_compatible_inner(v1, v2, false)
            }
            (Type::List(a), Type::List(b)) => self.types_compatible_inner(a, b, false),
            (Type::Optional(a), Type::Optional(b)) => {
                self.types_compatible_inner(a, b, allow_service_coercion)
            }
            (Type::Reply(a), Type::Reply(b)) => self.types_compatible_inner(a, b, false),
            (Type::ReplyTo(a), Type::ReplyTo(b)) => self.types_compatible_inner(a, b, false),
            (Type::Submit(a), Type::Submit(b)) => self.types_compatible_inner(a, b, false),
            (
                Type::Function {
                    parameters: left,
                    result: left_result,
                },
                Type::Function {
                    parameters: right,
                    result: right_result,
                },
            ) => {
                left.len() == right.len()
                    && left
                        .iter()
                        .zip(right)
                        .all(|((_, a), (_, b))| self.types_compatible_inner(a, b, false))
                    && self.types_compatible_inner(left_result, right_result, false)
            }
            (a, Type::Optional(inner)) => {
                self.types_compatible_inner(a, inner, allow_service_coercion)
            }
            _ => false,
        }
    }

    pub(super) fn require(&mut self, actual: &Type, expected: &Type, span: Span) {
        if self.check_service_injection(actual, expected, span) {
            return;
        }
        // A `Reply` constructor without an `Ok` payload cannot infer its
        // inner type on its own. When the value is checked against a concrete
        // `Reply<T>` annotation or parameter, record the resolution keyed by
        // the value expression span so lowering can build the matching
        // `$Reply$` record schema instead of the unknown fallback. The whole
        // expression resolution is recorded as well: when the value is itself
        // a branch join of unconstrained constructors, lowering coerces every
        // arm into this annotated layout.
        if let (Type::Reply(inner), Type::Reply(inner2)) = (actual, expected)
            && matches!(inner.as_ref(), Type::Unknown)
            && !matches!(inner2.as_ref(), Type::Unknown)
        {
            self.reply_inner_types
                .insert((self.source_id(), span), inner2.as_ref().clone());
            self.reply_expr_types
                .insert((self.source_id(), span), expected.clone());
        }
        if let (Type::Submit(inner), Type::Submit(inner2)) = (actual, expected)
            && matches!(inner.as_ref(), Type::Unknown)
            && !matches!(inner2.as_ref(), Type::Unknown)
        {
            self.reply_inner_types
                .insert((self.source_id(), span), inner2.as_ref().clone());
            self.reply_expr_types
                .insert((self.source_id(), span), expected.clone());
        }
        if let Type::Map(k, v) = expected {
            self.map_types.insert(
                (self.source_id(), span),
                (k.as_ref().clone(), v.as_ref().clone()),
            );
        }
        if !self.types_compatible(actual, expected) {
            self.error("T005", format!("expected {expected}, found {actual}"), span);
        }
    }

    pub(super) fn join_branch_types(&mut self, first: &Type, second: &Type, span: Span) -> Type {
        if matches!(first, Type::Unknown | Type::Never) {
            return second.clone();
        }
        if matches!(second, Type::Unknown | Type::Never) {
            return first.clone();
        }
        if first == second {
            return first.clone();
        }
        match (first, second) {
            (Type::Null, Type::Optional(_)) => second.clone(),
            (Type::Optional(_), Type::Null) => first.clone(),
            (Type::EmptyList, Type::List(_)) => second.clone(),
            (Type::List(_), Type::EmptyList) => first.clone(),
            (Type::EmptyMap, Type::Map(_, _)) => second.clone(),
            (Type::Map(_, _), Type::EmptyMap) => first.clone(),
            (Type::Map(k1, v1), Type::Map(k2, v2)) => Type::Map(
                Box::new(self.join_branch_types(k1, k2, span)),
                Box::new(self.join_branch_types(v1, v2, span)),
            ),
            (Type::List(a), Type::List(b)) => {
                Type::List(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::Null, other) if !matches!(other, Type::Unit | Type::Null) => {
                self.optional_branch_type(other, span)
            }
            (other, Type::Null) if !matches!(other, Type::Unit | Type::Null) => {
                self.optional_branch_type(other, span)
            }
            (Type::Optional(a), Type::Optional(b)) => {
                Type::Optional(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::Reply(a), Type::Reply(b)) => {
                Type::Reply(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::ReplyTo(a), Type::ReplyTo(b)) => {
                Type::ReplyTo(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::Submit(a), Type::Submit(b)) => {
                Type::Submit(Box::new(self.join_branch_types(a, b, span)))
            }
            (Type::Optional(a), b) if self.types_compatible(b, a) => first.clone(),
            (a, Type::Optional(b)) if self.types_compatible(a, b) => second.clone(),
            (Type::Pid, Type::ActorPid(_)) | (Type::ActorPid(_), Type::Pid) => Type::Pid,
            _ => {
                self.require(second, first, span);
                first.clone()
            }
        }
    }

    fn optional_branch_type(&mut self, other: &Type, span: Span) -> Type {
        if other.contains_function() {
            self.error("T002", "function values cannot be optional", span);
            Type::Unknown
        } else {
            Type::Optional(Box::new(other.clone()))
        }
    }
}
