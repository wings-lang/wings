use super::*;

pub(super) fn substitute(ty: &TypeExpr, args: &Scope) -> TypeExpr {
    let mut output = ty.clone();
    fn visit(ty: &mut TypeExpr, args: &Scope) {
        match &mut ty.kind {
            TypeKind::Named(name) => {
                if let Some(bound) = args.get(&name.text) {
                    *ty = bound.clone();
                }
            }
            TypeKind::Optional(item)
            | TypeKind::List(item)
            | TypeKind::Reply(item)
            | TypeKind::ReplyTo(item)
            | TypeKind::Submit(item) => visit(item, args),
            TypeKind::Map(key, value) => {
                visit(key, args);
                visit(value, args);
            }
            TypeKind::Tuple(items) => {
                for item in items {
                    visit(item, args);
                }
            }
            _ => {}
        }
    }
    visit(&mut output, args);
    output
}

fn collect(formal: &TypeExpr, actual: &TypeExpr, names: &[String], args: &mut Scope) -> bool {
    match (&formal.kind, &actual.kind) {
        (TypeKind::Named(name), _) if names.contains(&name.text) => match args.get(&name.text) {
            Some(previous) => type_key(previous) == type_key(actual),
            None => {
                args.insert(name.text.clone(), actual.clone());
                true
            }
        },
        (TypeKind::Optional(left), TypeKind::Optional(right))
        | (TypeKind::List(left), TypeKind::List(right))
        | (TypeKind::Reply(left), TypeKind::Reply(right))
        | (TypeKind::ReplyTo(left), TypeKind::ReplyTo(right))
        | (TypeKind::Submit(left), TypeKind::Submit(right)) => collect(left, right, names, args),
        (TypeKind::Optional(inner), _) => collect(inner, actual, names, args),
        (TypeKind::Map(left, right), TypeKind::Map(key, value)) => {
            collect(left, key, names, args) && collect(right, value, names, args)
        }
        (TypeKind::Tuple(left), TypeKind::Tuple(right)) => left
            .iter()
            .zip(right)
            .all(|(formal, actual)| collect(formal, actual, names, args)),
        _ => true,
    }
}

impl Pass<'_, '_> {
    pub(super) fn instance(&self, ty: &TypeExpr) -> Option<(&str, &[TypeExpr])> {
        let TypeKind::Named(name) = &ty.kind else {
            return None;
        };
        self.generics
            .instances
            .iter()
            .find(|(_, _, instance)| *instance == name.text)
            .map(|(name, types, _)| (name.text.as_str(), types.as_slice()))
    }

    fn ambiguous(&mut self, name: &Name) {
        if self.diagnostics.len() < MAX_DIAGNOSTICS {
            self.diagnostics.push(Diagnostic::error(
                "T005",
                format!(
                    "cannot infer type arguments for '{}'; specify explicit ::<T> arguments",
                    name.text
                ),
                name.span,
            ));
        }
    }

    pub(super) fn apply(
        &mut self,
        name: &mut Name,
        variant: Option<&str>,
        actual: &[(Option<&str>, Option<TypeExpr>)],
        expected: Option<&TypeExpr>,
    ) -> Option<TypeExpr> {
        let explicit = self
            .generics
            .instances
            .iter()
            .find(|(_, _, instance)| *instance == name.text);
        let base = explicit.map_or(name.text.as_str(), |(base, _, _)| &base.text);
        let (params, shape) = self.catalog.templates.get(base)?;
        let mut args = Scope::new();
        let mut valid = true;
        if let Some((_, types, _)) = explicit {
            args.extend(params.iter().cloned().zip(types.iter().cloned()));
        } else {
            let unify = |formal: &TypeExpr, ty: &TypeExpr, args: &mut Scope| {
                if let Some(formals) = self
                    .catalog
                    .applied
                    .get(base)
                    .and_then(|types| types.get(&formal.span))
                {
                    let TypeKind::Named(expected) = &formal.kind else {
                        return false;
                    };
                    let Some((actual, types)) = self.instance(ty) else {
                        return true;
                    };
                    return actual == expected.text
                        && types.len() == formals.len()
                        && formals
                            .iter()
                            .zip(types)
                            .all(|(param, value)| collect(param, value, params, args));
                }
                collect(formal, ty, params, args)
            };
            let mut constrain = |index: usize, formal: &TypeExpr| {
                if let Some((_, Some(ty))) = actual.get(index) {
                    valid &= unify(formal, ty, &mut args);
                }
            };
            match shape {
                TemplateShape::Function(parameters, result) => {
                    for (index, param) in parameters.iter().enumerate() {
                        constrain(index, &param.ty);
                    }
                    if let (Some(formal), Some(ty)) = (result, expected)
                        && args.len() < params.len()
                    {
                        valid &= unify(formal, ty, &mut args);
                    }
                }
                TemplateShape::Enum(variants) => {
                    let variant = variants
                        .iter()
                        .find(|item| Some(item.name.text.as_str()) == variant)?;
                    match &variant.fields {
                        EnumVariantFields::Tuple(items) => {
                            for (index, ty) in items.iter().enumerate() {
                                constrain(index, ty);
                            }
                        }
                        EnumVariantFields::Named(items) => {
                            for field in items {
                                if let Some(index) = actual
                                    .iter()
                                    .position(|(key, _)| *key == Some(&field.name.text))
                                {
                                    constrain(index, &field.ty);
                                }
                            }
                        }
                        EnumVariantFields::Unit => {}
                    }
                    if let Some((context, types)) = expected.and_then(|ty| self.instance(ty))
                        && context == base
                    {
                        args.extend(params.iter().cloned().zip(types.iter().cloned()));
                    }
                }
            }
            if !valid || args.len() != params.len() {
                self.ambiguous(name);
                return None;
            }
            let types = params.iter().map(|param| args[param].clone()).collect();
            if let Err(error) = self.generics.register(name, types) {
                self.diagnostics.push(error);
                return None;
            }
        }
        match shape {
            TemplateShape::Function(_, result) => result.as_ref().map(|ty| substitute(ty, &args)),
            TemplateShape::Enum(_) => Some(named(&name.text, name.span)),
        }
    }

    pub(super) fn pattern(
        &mut self,
        pattern: &mut MatchPattern,
        ty: Option<&TypeExpr>,
        scope: &mut Scope,
    ) {
        match pattern {
            MatchPattern::Binding(name) => {
                let ty = ty.map(|ty| match &ty.kind {
                    TypeKind::Optional(inner) => inner.as_ref().clone(),
                    _ => ty.clone(),
                });
                bind(scope, name, ty);
            }
            MatchPattern::EnumVariant {
                enum_name,
                variant,
                args,
                ..
            } => {
                let Some((base, types)) = ty.and_then(|ty| self.instance(ty)) else {
                    return;
                };
                if enum_name.text == base {
                    enum_name.text = type_key(ty.unwrap());
                }
                let Some((params, TemplateShape::Enum(variants))) =
                    self.catalog.templates.get(base)
                else {
                    return;
                };
                let Some(decl) = variants.iter().find(|item| item.name.text == variant.text) else {
                    return;
                };
                let bindings = params.iter().cloned().zip(types.iter().cloned()).collect();
                match (args, &decl.fields) {
                    (EnumPatternArgs::Tuple(patterns), EnumVariantFields::Tuple(items)) => {
                        for (pat, field) in patterns.iter_mut().zip(items) {
                            self.pattern(pat, Some(&substitute(field, &bindings)), scope);
                        }
                    }
                    (EnumPatternArgs::Named(patterns), EnumVariantFields::Named(items)) => {
                        for (name, pat) in patterns {
                            let ty = items
                                .iter()
                                .find(|item| item.name.text == name.text)
                                .map(|item| substitute(&item.ty, &bindings));
                            self.pattern(pat, ty.as_ref(), scope);
                        }
                    }
                    _ => {}
                }
            }
            MatchPattern::Or { patterns, .. } => {
                for pattern in patterns {
                    self.pattern(pattern, ty, scope);
                }
            }
            MatchPattern::ConsList { head, tail, .. } => {
                if let Some(TypeExpr {
                    kind: TypeKind::List(item),
                    ..
                }) = ty
                {
                    self.pattern(head, Some(item), scope);
                    self.pattern(tail, ty, scope);
                }
            }
            MatchPattern::Tuple { elements, .. } => {
                if let Some(TypeExpr {
                    kind: TypeKind::Tuple(items),
                    ..
                }) = ty
                {
                    for (pat, item_ty) in elements.iter_mut().zip(items) {
                        self.pattern(pat, Some(item_ty), scope);
                    }
                }
            }
            MatchPattern::Struct { fields, .. } => {
                for (_, pat) in fields {
                    self.pattern(pat, None, scope);
                }
            }
            _ => {}
        }
    }
}
