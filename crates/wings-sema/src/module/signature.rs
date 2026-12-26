use super::*;
use crate::TypeDeclKind;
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
                    if self.public_type(field, definitions, &public) {
                        continue;
                    }
                    let ty = owner
                        .text
                        .get(field.span.start..field.span.end)
                        .unwrap_or(&field.text);
                    errors.push(ModuleDiagnostic {
                        path: owner.path.clone(),
                        diagnostic: Diagnostic::error("M012", format!("public API '{name}' exposes type '{ty}' not exported by '{}'; use 'pub' or 'pub import'", path.display()), field.span),
                    });
                }
            }
        }
        self.diagnostics.extend(errors);
    }

    fn public_type(
        &self,
        field: &Name,
        definitions: &HashMap<String, DefId>,
        public: &HashSet<DefId>,
    ) -> bool {
        let mut pending = vec![field];
        let mut visited = HashSet::new();
        while let Some(name) = pending.pop() {
            if crate::types::builtin_type(&name.text).is_some() {
                continue;
            }
            let Some(id) = definitions.get(&name.text) else {
                return false;
            };
            if public.contains(id) || !visited.insert(*id) {
                continue;
            }
            let Some(origin) = self.template_origins.get(id) else {
                return false;
            };
            if origin.is_some_and(|template| !public.contains(&template)) {
                return false;
            }
            pending.extend(self.owner(id.source).dependencies(id.kind, true));
        }
        true
    }
}

impl LoadedModule {
    pub(super) fn dependencies(&self, kind: ExportKind, public_api: bool) -> Vec<&Name> {
        let program = &self.parsed.program;
        let mut deps = Dependencies::default();
        match kind {
            ExportKind::Template(_) => {}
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
            ExportKind::Enum(index) => deps.variants(&program.enums[index]),
            ExportKind::Service(index) => {
                let service = &program.services[index];
                for message in &service.messages {
                    deps.fields(&message.parameters);
                    if let Some(reply) = &message.reply_type {
                        deps.ty(reply);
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
                for service in &actor.implements {
                    deps.names.push(service);
                }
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
                if let Some(dyn_child) = &supervisor.dynamic {
                    deps.names.push(&dyn_child.actor);
                }
            }
        }
        deps.names
    }
}

pub(crate) fn order_specializations(program: &Program, order: &mut [(usize, TypeDeclKind)]) {
    if order.len() > 32
        || !program
            .enums
            .iter()
            .any(|decl| decl.name.text.contains("$gx"))
    {
        return;
    }
    let mut requirements = HashMap::new();
    for (index, decl) in program.enums.iter().enumerate() {
        if decl.name.text.contains("$gx") {
            let mut deps = Dependencies::default();
            deps.variants(decl);
            requirements.insert(index, deps.names);
        }
    }
    for start in 0..order.len() {
        let Some(next) = order[start..].iter().position(|(_, kind)| {
            let TypeDeclKind::Enum(index) = kind else {
                return true;
            };
            let Some(deps) = requirements.get(index) else {
                return true;
            };
            !order[start..].iter().any(|(_, other)| {
                let name = match other {
                    TypeDeclKind::Enum(index) => &program.enums[*index].name,
                    TypeDeclKind::Struct(index) => &program.structs[*index].name,
                };
                deps.iter().any(|dep| dep.text == name.text)
            })
        }) else {
            break;
        };
        order[start..=start + next].rotate_right(1);
    }
}

#[derive(Default)]
struct Dependencies<'source> {
    names: Vec<&'source Name>,
}

impl<'source> Dependencies<'source> {
    fn variants(&mut self, decl: &'source wings_syntax::ast::EnumDecl) {
        for variant in &decl.variants {
            match &variant.fields {
                EnumVariantFields::Unit => {}
                EnumVariantFields::Tuple(items) => items.iter().for_each(|item| self.ty(item)),
                EnumVariantFields::Named(fields) => self.fields(fields),
            }
        }
    }

    fn fields(&mut self, items: &'source [Parameter]) {
        for item in items {
            self.ty(&item.ty);
        }
    }

    fn ty(&mut self, ty: &'source TypeExpr) {
        match &ty.kind {
            TypeKind::Named(name) | TypeKind::ActorPid(name) => self.names.push(name),
            TypeKind::Tuple(items) => items.iter().for_each(|item| self.ty(item)),
            TypeKind::List(inner)
            | TypeKind::Optional(inner)
            | TypeKind::Reply(inner)
            | TypeKind::ReplyTo(inner)
            | TypeKind::Submit(inner) => self.ty(inner),
            TypeKind::Map(key, value) => {
                self.ty(key);
                self.ty(value);
            }
            TypeKind::Function { parameters, result } => {
                parameters.iter().for_each(|parameter| self.ty(parameter));
                self.ty(result);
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
