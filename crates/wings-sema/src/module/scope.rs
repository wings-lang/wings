use std::hash::{DefaultHasher, Hash, Hasher};

use wings_syntax::ast::Name;

use super::*;
use crate::types::{builtin_type, is_builtin_callable};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct DefId {
    pub source: SourceId,
    pub kind: ExportKind,
}

#[derive(Clone)]
pub(super) struct Binding {
    pub id: DefId,
    pub public: bool,
    pub span: Span,
    pub symbol: (SourceId, Span),
    pub internal: String,
}

impl LoaderState<'_> {
    pub(super) fn owner(&self, source: SourceId) -> &LoadedModule {
        &self.modules[&self.source_paths[source.0 as usize]]
    }

    pub(super) fn resolve_scopes(&mut self, entry: &Path) -> HashMap<String, DefId> {
        let mut names = HashSet::new();
        let mut qualify = HashSet::new();
        for path in &self.order {
            let mut module = self.modules.remove(path).unwrap();
            let program = &module.parsed.program;
            let mut exports = collect_exports(program);
            for (index, (name, public, _)) in module.generics.declarations.iter().enumerate() {
                if exports
                    .insert(
                        name.text.clone(),
                        (ExportKind::Template(index), *public, name.span),
                    )
                    .is_some()
                {
                    self.diagnostics.push(ModuleDiagnostic {
                        path: path.clone(),
                        diagnostic: Diagnostic::error(
                            "M007",
                            "duplicate template or protocol name",
                            name.span,
                        ),
                    });
                }
            }
            for (name, (kind, public, span)) in exports {
                if !names.insert(name.clone()) {
                    qualify.insert(name.clone());
                }
                module.bindings.insert(
                    name.clone(),
                    Binding {
                        id: DefId {
                            source: module.source,
                            kind,
                        },
                        public,
                        span,
                        symbol: (module.source, span),
                        internal: name,
                    },
                );
            }
            for actor in &program.actors {
                qualify.extend(actor.functions.iter().map(|decl| decl.name.text.clone()));
                qualify.extend(actor.structs.iter().map(|decl| decl.name.text.clone()));
                qualify.extend(actor.enums.iter().map(|decl| decl.name.text.clone()));
            }
            let before = self.diagnostics.len();
            module.bind_imports(&self.modules, &mut self.diagnostics);
            module.import_error =
                before != self.diagnostics.len() || module.resolved_imports.contains(&None);
            for (local, binding) in &module.bindings {
                if local != &binding.internal {
                    qualify.insert(binding.internal.clone());
                }
            }
            self.modules.insert(path.clone(), module);
        }

        let mut definitions = HashMap::new();
        let mut identities = HashMap::new();
        let package_keys = self.project.package_keys();
        for path in &self.order {
            let module = &self.modules[path];
            let mut key = DefaultHasher::new();
            if let Some((root, package)) = path
                .ancestors()
                .find_map(|dir| package_keys.get_key_value(dir))
            {
                package.hash(&mut key);
                path.strip_prefix(root).unwrap().hash(&mut key);
            } else {
                let shared = entry
                    .components()
                    .zip(path.components())
                    .take_while(|(left, right)| left == right)
                    .count();
                (entry.components().count() - shared).hash(&mut key);
                for component in path.components().skip(shared) {
                    component.hash(&mut key);
                }
            }
            for (name, binding) in &module.bindings {
                if binding.id.source != module.source {
                    continue;
                }
                let internal = if path != entry
                    && qualify.contains(name)
                    && !name.is_empty()
                    && builtin_type(name).is_none()
                    && !is_builtin_callable(name)
                    && name != "_"
                {
                    let mut hash = key.clone();
                    name.hash(&mut hash);
                    std::mem::discriminant(&binding.id.kind).hash(&mut hash);
                    let prefix = name.get(..name.len().min(128)).unwrap_or("W");
                    format!("{prefix}${:016x}", hash.finish())
                } else {
                    name.clone()
                };
                if definitions.insert(internal.clone(), binding.id).is_some() {
                    self.diagnostics.push(ModuleDiagnostic {
                        path: path.clone(),
                        diagnostic: Diagnostic::error(
                            "M008",
                            "conflicting module declaration identity",
                            binding.span,
                        ),
                    });
                }
                identities.insert(binding.id, internal);
            }
        }
        for path in &self.order {
            let module = self.modules.get_mut(path).unwrap();
            for binding in module.bindings.values_mut() {
                binding.internal.clone_from(&identities[&binding.id]);
            }
        }
        self.expand_templates(&mut definitions);
        for module in self.modules.values_mut() {
            resolve::resolve_program(&mut module.parsed.program, &module.bindings);
        }
        definitions
    }
}

impl LoadedModule {
    fn bind_imports(
        &mut self,
        modules: &HashMap<PathBuf, LoadedModule>,
        diagnostics: &mut Vec<ModuleDiagnostic>,
    ) {
        let mut error = |code, message, span| {
            diagnostics.push(ModuleDiagnostic {
                path: self.path.clone(),
                diagnostic: Diagnostic::error(code, message, span),
            })
        };
        for (import, target) in self
            .parsed
            .program
            .imports
            .iter()
            .zip(&self.resolved_imports)
        {
            let Some(target) = target.as_ref().and_then(|path| modules.get(path)) else {
                continue;
            };
            for item in &import.items {
                let Name {
                    text: original,
                    span,
                } = &item.name;
                let local = item.binding();
                let name = &local.text;
                if original.is_empty() || name.is_empty() {
                    continue;
                }
                if let Some(previous) = self.bindings.get(name) {
                    let code = if previous.id.source == self.source {
                        "M007"
                    } else {
                        "M006"
                    };
                    error(
                        code,
                        format!(
                            "duplicate binding '{name}' (first at byte {}); use 'as' to rename the import",
                            previous.span.start
                        ),
                        local.span,
                    );
                    continue;
                }
                let Some(binding) = target.bindings.get(original) else {
                    error(
                        "M004",
                        format!(
                            "module '{}' has no top-level item named '{original}'",
                            import.path
                        ),
                        *span,
                    );
                    continue;
                };
                if !binding.public {
                    error(
                        "M005",
                        format!(
                            "item '{original}' in module '{}' is private (mark it 'pub' to export)",
                            import.path
                        ),
                        *span,
                    );
                    continue;
                }
                if item.alias.is_some() && !valid_alias(binding.id.kind, name, original) {
                    error(
                        "M007",
                        format!("invalid or reserved import alias '{name}'"),
                        local.span,
                    );
                    continue;
                }
                self.bindings.insert(
                    name.clone(),
                    Binding {
                        public: import.is_pub,
                        span: local.span,
                        symbol: item
                            .alias
                            .as_ref()
                            .map_or(binding.symbol, |alias| (self.source, alias.span)),
                        ..binding.clone()
                    },
                );
            }
        }
    }
}

fn valid_alias(kind: ExportKind, name: &str, original: &str) -> bool {
    if builtin_type(name).is_some() || is_builtin_callable(name) || name == "_" {
        return false;
    }
    match kind {
        ExportKind::Template(_) if crate::is_snake_case(original) => crate::is_snake_case(name),
        ExportKind::Function(_) => crate::is_snake_case(name),
        ExportKind::Const(_) => crate::is_upper_snake_case(name),
        _ => crate::is_pascal_case(name),
    }
}
