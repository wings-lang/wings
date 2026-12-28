use super::*;
use wings_syntax::ast::{Name, TypeExpr, TypeKind};
use wings_syntax::type_key;

#[derive(Default)]
struct Expansion {
    catalogs: HashMap<SourceId, crate::infer::Catalog>,
    instances: HashMap<(Option<DefId>, Vec<String>), (String, DefId)>,
    tokens: usize,
    local: HashMap<SourceId, (usize, usize)>,
}

struct ExpandRequest {
    source: SourceId,
    name: Name,
    args: Vec<TypeExpr>,
    dependencies: Vec<String>,
}

fn qualify(
    ty: &mut TypeExpr,
    module: &LoadedModule,
    names: &mut Vec<String>,
) -> Result<(), Diagnostic> {
    let actor = matches!(ty.kind, TypeKind::ActorPid(_));
    match &mut ty.kind {
        TypeKind::Named(name) | TypeKind::ActorPid(name) => {
            if let Some(binding) =
                module
                    .bindings
                    .get(&name.text)
                    .filter(|binding| match binding.id.kind {
                        ExportKind::Actor(_) | ExportKind::Service(_) => actor,
                        ExportKind::TypeAlias(_) | ExportKind::Struct(_) | ExportKind::Enum(_) => {
                            !actor
                        }
                        _ => false,
                    })
            {
                name.text.clone_from(&binding.internal);
                names.push(name.text.clone());
            } else if (actor || crate::types::builtin_type(&name.text).is_none())
                && !module.implicit.contains(&name.text)
            {
                return Err(Diagnostic::error(
                    "T002",
                    format!("unknown generic type argument '{}'", name.text),
                    name.span,
                ));
            }
        }
        TypeKind::Tuple(items) => items
            .iter_mut()
            .try_for_each(|item| qualify(item, module, names))?,
        TypeKind::Optional(inner)
        | TypeKind::List(inner)
        | TypeKind::Reply(inner)
        | TypeKind::ReplyTo(inner)
        | TypeKind::Submit(inner) => qualify(inner, module, names)?,
        TypeKind::Map(key, value) => {
            qualify(key, module, names)?;
            qualify(value, module, names)?;
        }
        TypeKind::Function { parameters, result } => {
            for parameter in parameters {
                qualify(parameter, module, names)?;
            }
            qualify(result, module, names)?;
        }
        TypeKind::Error | TypeKind::Unit => {}
    }
    Ok(())
}

impl LoaderState<'_> {
    fn inference_catalog(&self, module: &LoadedModule) -> crate::infer::Catalog {
        let mut catalog = crate::infer::Catalog::new(&module.parsed.program, &module.generics);
        for (alias, binding) in &module.bindings {
            if binding.id.source == module.source {
                continue;
            }
            let owner = self.owner(binding.id.source);
            match binding.id.kind {
                ExportKind::Template(index) => catalog.template(
                    alias,
                    &owner.generics,
                    &owner.generics.declarations[index].0.text,
                ),
                ExportKind::Function(index) => {
                    let function = &owner.parsed.program.functions[index];
                    catalog.function(alias, function);
                    let Some(TypeExpr {
                        kind: TypeKind::Named(result),
                        ..
                    }) = &function.result
                    else {
                        continue;
                    };
                    let Some((template, args, _)) = owner
                        .generics
                        .instances
                        .iter()
                        .find(|(_, _, id)| *id == result.text)
                    else {
                        continue;
                    };
                    let visible = |name: &str| -> Option<String> {
                        if name == "Result" || crate::types::builtin_type(name).is_some() {
                            return Some(name.into());
                        }
                        let source = owner.bindings.get(name)?;
                        module
                            .bindings
                            .iter()
                            .filter_map(|(local, binding)| {
                                (binding.id == source.id).then_some(local)
                            })
                            .min()
                            .cloned()
                    };
                    let Some(template) = visible(&template.text) else {
                        continue;
                    };
                    let mut args = args.clone();
                    if args.iter_mut().all(|ty| translate_argument(ty, &visible)) {
                        catalog
                            .imported_results
                            .insert(alias.clone(), (template, args));
                    }
                }
                _ => {}
            }
        }
        catalog
    }

    pub(super) fn expand_templates(&mut self, definitions: &mut HashMap<String, DefId>) {
        let mut expansion = Expansion::default();
        let mut pending = std::collections::VecDeque::new();
        for path in &self.order {
            let catalog = self.inference_catalog(&self.modules[path]);
            let module = self.modules.get_mut(path).unwrap();
            if module.parsed.diagnostics.is_empty() {
                catalog.infer(&mut module.generics, &mut module.parsed);
                self.diagnostics
                    .extend(
                        module
                            .parsed
                            .diagnostics
                            .iter()
                            .map(|diagnostic| ModuleDiagnostic {
                                path: path.clone(),
                                diagnostic: diagnostic.clone(),
                            }),
                    );
            }
            expansion.catalogs.insert(module.source, catalog);
            if module.parsed.diagnostics.is_empty() {
                pending.extend(
                    (0..module.generics.instances.len()).map(|index| (module.source, index)),
                );
            }
        }
        while let Some((source, index)) = pending.pop_front() {
            let caller = self.owner(source);
            let (name, mut args, placeholder) = caller.generics.instances[index].clone();
            let mut dependencies = Vec::new();
            let valid = args
                .iter_mut()
                .try_for_each(|arg| qualify(arg, caller, &mut dependencies));
            let result = valid.and_then(|()| {
                self.expand_one(
                    ExpandRequest {
                        source,
                        name: name.clone(),
                        args,
                        dependencies,
                    },
                    definitions,
                    &mut expansion,
                    &mut pending,
                )
            });
            let module = self
                .modules
                .get_mut(&self.source_paths[source.0 as usize])
                .unwrap();
            match result {
                Ok((internal, id)) => {
                    module.implicit.push(internal.clone());
                    module.bindings.insert(
                        placeholder,
                        Binding {
                            id,
                            internal,
                            public: false,
                            span: name.span,
                            symbol: (source, name.span),
                        },
                    );
                }
                Err(diagnostic) => {
                    self.diagnostics.push(ModuleDiagnostic {
                        path: module.path.clone(),
                        diagnostic,
                    });
                    module.import_error = true;
                    if self.diagnostics.len() >= wings_source::MAX_DIAGNOSTICS {
                        break;
                    }
                }
            }
        }
    }

    fn expand_one(
        &mut self,
        request: ExpandRequest,
        definitions: &mut HashMap<String, DefId>,
        expansion: &mut Expansion,
        pending: &mut std::collections::VecDeque<(SourceId, usize)>,
    ) -> Result<(String, DefId), Diagnostic> {
        let ExpandRequest {
            source,
            mut name,
            args,
            dependencies,
        } = request;
        let span = name.span;
        let error = |message: &str| Diagnostic::error("M014", message, span);
        let (origin, cost) = if name.text == "Result" {
            if args.len() != 2 {
                return Err(error("Result requires two type arguments"));
            }
            (None, 1)
        } else {
            let binding = self
                .owner(source)
                .bindings
                .get(&name.text)
                .ok_or_else(|| error("unknown generic declaration"))?;
            let ExportKind::Template(index) = binding.id.kind else {
                return Err(error("expected a generic declaration"));
            };
            let owner = self.owner(binding.id.source);
            name = owner.generics.declarations[index].0.clone();
            let (params, cost) = owner
                .generics
                .signature(&name.text)
                .ok_or_else(|| error("protocol cannot be instantiated"))?;
            if params.len() != args.len() {
                return Err(error("wrong number of generic arguments"));
            }
            for ((_, bound), arg) in params.iter().zip(&args) {
                if let Some(bound) = bound
                    && !self.satisfies(owner, bound, arg, definitions)
                {
                    return Err(Diagnostic::error(
                        "M014",
                        format!("type does not satisfy protocol '{}'", bound.text),
                        arg.span,
                    ));
                }
            }
            (Some(binding.id), cost)
        };
        let key = (origin, args.iter().map(type_key).collect::<Vec<_>>());
        if let Some(existing) = expansion.instances.get(&key) {
            return Ok(existing.clone());
        }
        let owner = origin.map_or(source, |id| id.source);
        let (count, tokens) = expansion.local.entry(owner).or_default();
        if *count >= 96
            || *tokens + cost > 65536
            || expansion.instances.len() >= 384
            || expansion.tokens + cost > 262144
        {
            return Err(error("generic expansion budget exceeded"));
        }
        *count += 1;
        *tokens += cost;
        expansion.tokens += cost;
        let internal = format!("{}$gx{}", name.text, expansion.instances.len());
        let module = self
            .modules
            .get_mut(&self.source_paths[owner.0 as usize])
            .unwrap();
        let program = &mut module.parsed.program;
        module.implicit.extend(dependencies);
        let start = module.generics.instances.len();
        let functions = program.functions.len();
        let diagnostics =
            module
                .generics
                .instantiate(&module.text, program, &name, args, internal.clone());
        if let Some(diagnostic) = diagnostics.into_iter().next() {
            return Err(error(&diagnostic.message));
        }
        for function in &mut program.functions[functions..] {
            let mut diagnostics = Vec::new();
            expansion.catalogs[&owner].specialized(
                &mut module.generics,
                function,
                &mut diagnostics,
            );
            if let Some(diagnostic) = diagnostics.into_iter().next() {
                return Err(error(&diagnostic.message));
            }
        }
        pending.extend((start..module.generics.instances.len()).map(|index| (owner, index)));
        let kind = if functions < program.functions.len() {
            ExportKind::Function(functions)
        } else {
            ExportKind::Enum(program.enums.len() - 1)
        };
        let id = DefId {
            source: owner,
            kind,
        };
        self.template_origins.insert(id, origin);
        definitions.insert(internal.clone(), id);
        expansion.instances.insert(key, (internal.clone(), id));
        Ok((internal, id))
    }

    fn satisfies(
        &self,
        owner: &LoadedModule,
        bound: &Name,
        arg: &TypeExpr,
        definitions: &HashMap<String, DefId>,
    ) -> bool {
        let TypeKind::Named(name) = &arg.kind else {
            return false;
        };
        let Some(DefId {
            source,
            kind: ExportKind::Struct(index),
        }) = definitions.get(&name.text)
        else {
            return false;
        };
        let record = self.owner(*source);
        let Some(binding) = owner.bindings.get(&bound.text) else {
            return false;
        };
        let ExportKind::Template(template) = binding.id.kind else {
            return false;
        };
        let origin = self.owner(binding.id.source);
        let protocol = &origin.generics.declarations[template].0;
        let Some(required) = origin.generics.protocols.get(&protocol.text) else {
            return false;
        };
        let canonical = |ty: &TypeExpr, module: &LoadedModule| {
            let mut ty = ty.clone();
            qualify(&mut ty, module, &mut Vec::new())
                .ok()
                .map(|()| type_key(&ty))
        };
        required.fields.iter().all(|field| {
            record.parsed.program.structs[*index]
                .fields
                .iter()
                .any(|actual| {
                    actual.name.text == field.name.text
                        && canonical(&actual.ty, record)
                            .is_some_and(|ty| Some(ty) == canonical(&field.ty, origin))
                })
        })
    }
}

fn translate_argument(ty: &mut TypeExpr, visible: &impl Fn(&str) -> Option<String>) -> bool {
    match &mut ty.kind {
        TypeKind::Named(name) | TypeKind::ActorPid(name) => {
            let Some(local) = visible(&name.text) else {
                return false;
            };
            name.text = local;
            true
        }
        TypeKind::List(inner)
        | TypeKind::Reply(inner)
        | TypeKind::ReplyTo(inner)
        | TypeKind::Submit(inner)
        | TypeKind::Optional(inner) => translate_argument(inner, visible),
        TypeKind::Map(key, value) => {
            translate_argument(key, visible) && translate_argument(value, visible)
        }
        TypeKind::Tuple(items) => items
            .iter_mut()
            .all(|item| translate_argument(item, visible)),
        TypeKind::Function { parameters, result } => {
            parameters
                .iter_mut()
                .all(|parameter| translate_argument(parameter, visible))
                && translate_argument(result, visible)
        }
        TypeKind::Error | TypeKind::Unit => false,
    }
}
