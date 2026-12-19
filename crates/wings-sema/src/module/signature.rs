use super::*;
use wings_syntax::ast::{
    EnumVariantFields, Expr, ExprKind, HandlerKind, Name, Parameter, TypeExpr, TypeKind,
};

impl LoaderState<'_> {
    pub(super) fn check_library_interfaces(&mut self, definitions: &HashMap<String, DefId>) {
        let mut errors = Vec::new();
        for path in self.project.library_entries() {
            let Some(entry) = self.modules.get(path) else {
                continue;
            };
            let mut exports: Vec<_> = entry
                .bindings
                .iter()
                .filter(|(_, binding)| binding.public)
                .collect();
            exports.sort_by_key(|(_, binding)| binding.span.start);
            let public: HashSet<_> = exports.iter().map(|(_, binding)| binding.id).collect();
            let mut checked = HashSet::new();
            for (name, binding) in exports {
                if !checked.insert(binding.id) {
                    continue;
                }
                let owner = self.owner(binding.id.source);
                for field in owner.dependencies(binding.id.kind, true) {
                    if crate::types::builtin_type(&field.text).is_some() {
                        continue;
                    }
                    if definitions
                        .get(&field.text)
                        .is_some_and(|id| public.contains(id))
                    {
                        continue;
                    }
                    let ty = &owner.text[field.span.start..field.span.end];
                    errors.push(ModuleDiagnostic {
                        path: owner.path.clone(),
                        diagnostic: Diagnostic::error("M012", format!("public API '{name}' exposes type '{ty}' not exported by '{}'; use 'pub' or 'pub import'", path.display()), field.span),
                    });
                }
            }
        }
        self.diagnostics.extend(errors);
    }
}

impl LoadedModule {
    pub(super) fn dependencies(&self, kind: ExportKind, public_api: bool) -> Vec<&Name> {
        let program = &self.parsed.program;
        let mut deps = Dependencies::default();
        match kind {
            ExportKind::Const(index) => {
                let decl = &program.consts[index];
                if let Some(ty) = &decl.ty {
                    deps.ty(ty);
                }
                if !public_api {
                    deps.constant(&decl.value);
                }
            }
            ExportKind::TypeAlias(index) => deps.ty(&program.type_aliases[index].target),
            ExportKind::Struct(index) => deps.fields(&program.structs[index].fields),
            ExportKind::Enum(index) => {
                for variant in &program.enums[index].variants {
                    match &variant.fields {
                        EnumVariantFields::Unit => {}
                        EnumVariantFields::Tuple(items) => {
                            for item in items {
                                deps.ty(item);
                            }
                        }
                        EnumVariantFields::Named(fields) => deps.fields(fields),
                    }
                }
            }
            ExportKind::Function(index) => {
                let function = &program.functions[index];
                deps.fields(&function.parameters);
                if let Some(result) = &function.result {
                    deps.ty(result);
                }
            }
            ExportKind::Actor(index) => {
                let actor = &program.actors[index];
                deps.fields(&actor.parameters);
                for handler in &actor.handlers {
                    if public_api && matches!(handler.kind, HandlerKind::Reply | HandlerKind::Down)
                    {
                        continue;
                    }
                    deps.fields(&handler.parameters);
                    if let Some(result) = &handler.reply_type {
                        deps.ty(result);
                    }
                }
            }
            ExportKind::Supervisor(index) => {
                let supervisor = &program.supervisors[index];
                deps.fields(&supervisor.parameters);
                deps.names
                    .extend(supervisor.children.iter().map(|child| &child.actor));
            }
        }
        deps.names
    }
}

#[derive(Default)]
struct Dependencies<'source> {
    names: Vec<&'source Name>,
}

impl<'source> Dependencies<'source> {
    fn fields(&mut self, items: &'source [Parameter]) {
        for item in items {
            self.ty(&item.ty);
        }
    }

    fn ty(&mut self, ty: &'source TypeExpr) {
        match &ty.kind {
            TypeKind::Named(name) | TypeKind::ActorPid(name) => self.names.push(name),
            TypeKind::Tuple(items) => items.iter().for_each(|item| self.ty(item)),
            TypeKind::List(inner) | TypeKind::Optional(inner) | TypeKind::Reply(inner) => {
                self.ty(inner)
            }
            TypeKind::Map(key, value) => {
                self.ty(key);
                self.ty(value);
            }
            TypeKind::Unit | TypeKind::Error => {}
        }
    }

    fn constant(&mut self, expr: &'source Expr) {
        match &expr.kind {
            ExprKind::Name(name) => self.names.push(name),
            ExprKind::Negate(inner) | ExprKind::Not(inner) => self.constant(inner),
            ExprKind::Binary { left, right, .. } => {
                self.constant(left);
                self.constant(right);
            }
            _ => {}
        }
    }
}
