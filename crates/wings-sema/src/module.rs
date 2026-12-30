mod api;
pub use api::public_api_with;
mod editor;
mod generics;
mod parse_cache;
pub use parse_cache::ModuleParseCache;
mod resolve;
mod scope;
mod signature;
pub(crate) use signature::order_specializations;
mod target;
mod testsuite;
mod testsuite_rewrite;
pub use testsuite::{TestCaseInfo, analyze_tests_with};
mod visibility;

pub use editor::{EditorIndex, ModuleSymbols};
use scope::{Binding, DefId};
use visibility::{build_visible_program, merge_and_analyze};

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use wings_source::{Diagnostic, SourceId, Span};
use wings_syntax::ast::Program;
use wings_syntax::{Generics, Parse, parse_module};

use crate::project::{EmptyProject, ProjectView, normalize_path};
use crate::source_map::ProgramSources;
use crate::{Analysis, analyze_merged_parsed};

const MAX_MODULE_IMPORT_DEPTH: usize = 64;
const MAX_MODULE_COUNT: usize = 1024;
const MAX_TOTAL_SOURCE_BYTES: usize = 32 << 20;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleDiagnostic {
    pub path: PathBuf,
    pub diagnostic: Diagnostic,
}

#[derive(Clone, Debug)]
pub struct ModuleAnalysis {
    pub entry: PathBuf,
    pub sources: HashMap<PathBuf, String>,
    pub diagnostics: Vec<ModuleDiagnostic>,
    pub analysis: Option<Analysis>,
}

impl ModuleAnalysis {
    pub fn has_errors(&self) -> bool {
        self.diagnostics.iter().any(|d| d.diagnostic.is_error())
    }

    pub fn is_ok(&self) -> bool {
        !self.has_errors() && self.analysis.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ExportKind {
    Template(usize),
    Const(usize),
    TypeAlias(usize),
    Struct(usize),
    Enum(usize),
    Service(usize),
    Function(usize),
    Actor(usize),
    Supervisor(usize),
}

struct LoadedModule {
    path: PathBuf,
    source: SourceId,
    text: String,
    parsed: Parse,
    generics: Generics,
    implicit: Vec<String>,
    bindings: HashMap<String, Binding>,
    import_error: bool,
    rank: usize,
    resolved_imports: Vec<Option<PathBuf>>,
}

pub fn analyze_file_with<F>(entry: &Path, loader: F) -> ModuleAnalysis
where
    F: FnMut(&Path) -> Result<String, String>,
{
    analyze_project_with(entry, &EmptyProject, loader, None)
}

pub fn analyze_project_with<F>(
    entry: &Path,
    project: &dyn ProjectView,
    loader: F,
    index: Option<&mut EditorIndex>,
) -> ModuleAnalysis
where
    F: FnMut(&Path) -> Result<String, String>,
{
    analyze_project(entry, project, loader, None, index, None, None)
}

pub fn analyze_project_with_cache<F>(
    entry: &Path,
    project: &dyn ProjectView,
    loader: F,
    cache: &mut ModuleParseCache,
    index: Option<&mut EditorIndex>,
) -> ModuleAnalysis
where
    F: FnMut(&Path) -> Result<String, String>,
{
    analyze_project(entry, project, loader, Some(cache), index, None, None)
}

fn analyze_project(
    entry: &Path,
    project: &dyn ProjectView,
    mut loader: impl FnMut(&Path) -> Result<String, String>,
    mut parse_cache: Option<&mut ModuleParseCache>,
    mut index: Option<&mut EditorIndex>,
    tests: Option<testsuite::TestOptions<'_>>,
    signatures: Option<&mut Vec<String>>,
) -> ModuleAnalysis {
    let entry_path = normalize_path(entry);
    let mut state = LoaderState {
        project,
        modules: HashMap::new(),
        order: Vec::new(),
        visiting: HashSet::new(),
        visited: HashSet::new(),
        source_paths: Vec::new(),
        total_source_bytes: 0,
        template_origins: HashMap::new(),
        diagnostics: Vec::new(),
    };

    state.load_recursive(
        &entry_path,
        LoadOrigin::Entry,
        0,
        &mut loader,
        &mut parse_cache,
    );
    if tests.is_none() {
        for (alias, export_path) in project.root_exports(&entry_path) {
            state.load_recursive(
                &export_path,
                LoadOrigin::Export(&alias),
                0,
                &mut loader,
                &mut parse_cache,
            );
        }
    }
    if let (Some(options), Some(entry)) = (tests, state.modules.get_mut(&entry_path)) {
        testsuite::install(&mut entry.parsed.program, options);
    }
    let definitions = state.resolve_scopes(&entry_path);
    if let Some(index) = index.as_deref_mut() {
        index.paths.clone_from(&state.source_paths);
        index.files.clear();
    }

    // Per-module import validation and isolated semantic checking.
    for path in &state.order {
        let Some(module) = state.modules.get(path) else {
            continue;
        };
        let parse_failed = !module.parsed.diagnostics.is_empty();
        if parse_failed && index.is_none() {
            continue;
        }
        if module.import_error && index.is_none() {
            continue;
        }
        let (visible_program, layout_only_names, sources) =
            build_visible_program(module, &state, &definitions);
        let local_const_count = module.parsed.program.consts.len();
        let local_type_alias_count = module.parsed.program.type_aliases.len();
        let local_struct_count = module.parsed.program.structs.len();
        let local_enum_count = module.parsed.program.enums.len();
        let local_service_count = module.parsed.program.services.len();
        let local_actor_count = module.parsed.program.actors.len();
        let local_supervisor_count = module.parsed.program.supervisors.len();
        let local_fn_count = module.parsed.program.functions.len();
        let file_len = module.text.len();
        let mut analysis = crate::analyze_module_parsed(
            Parse {
                program: visible_program,
                diagnostics: Vec::new(),
            },
            file_len,
            crate::LocalDeclCounts {
                actors: local_actor_count,
                supervisors: local_supervisor_count,
                functions: local_fn_count,
            },
            crate::ModuleVisibility {
                local_struct_count,
                local_enum_count,
                local_service_count,
                local_const_count,
                local_type_alias_count,
                layout_only_names,
            },
            sources,
            module.source,
        );
        let names = editor::DisplayNames::new(module);
        for diagnostic in &mut analysis.diagnostics {
            diagnostic.message = names.render(std::mem::take(&mut diagnostic.message));
        }
        if let Some(index) = index.as_deref_mut() {
            index.insert(module, &state, &mut analysis, names);
            if parse_failed || module.import_error {
                continue;
            }
        }
        append_analysis_diagnostics(&mut state.diagnostics, analysis, path, &state.source_paths);
    }

    if !state.diagnostics.iter().any(|d| d.diagnostic.is_error()) {
        state.check_library_interfaces(&definitions);
    }
    let analysis = state.analyze_target(&entry_path);
    if analysis.is_some()
        && let Some(output) = signatures
    {
        *output = state.public_signatures(&entry_path);
    }
    ModuleAnalysis {
        entry: entry_path,
        sources: state
            .modules
            .into_iter()
            .map(|(path, module)| (path, module.text))
            .collect(),
        diagnostics: state.diagnostics,
        analysis,
    }
}

struct LoaderState<'project> {
    project: &'project dyn ProjectView,
    modules: HashMap<PathBuf, LoadedModule>,
    order: Vec<PathBuf>,
    visiting: HashSet<PathBuf>,
    visited: HashSet<PathBuf>,
    source_paths: Vec<PathBuf>,
    total_source_bytes: usize,
    template_origins: HashMap<DefId, Option<DefId>>,
    diagnostics: Vec<ModuleDiagnostic>,
}

#[derive(Clone, Copy)]
enum LoadOrigin<'a> {
    Entry,
    Export(&'a str),
    Import(&'a Path, &'a str, Span),
}

impl LoaderState<'_> {
    fn reject_budget(
        &mut self,
        origin: LoadOrigin<'_>,
        fallback_path: &Path,
        message: impl Into<String>,
    ) {
        let (path, span) = match origin {
            LoadOrigin::Import(from_path, _, span) => (from_path.to_path_buf(), span),
            LoadOrigin::Entry | LoadOrigin::Export(_) => {
                (fallback_path.to_path_buf(), Span::new(0, 0))
            }
        };
        self.diagnostics.push(ModuleDiagnostic {
            path,
            diagnostic: Diagnostic::error("M009", message, span),
        });
    }

    fn load_recursive<F>(
        &mut self,
        path: &Path,
        origin: LoadOrigin<'_>,
        depth: usize,
        loader: &mut F,
        parse_cache: &mut Option<&mut ModuleParseCache>,
    ) where
        F: FnMut(&Path) -> Result<String, String>,
    {
        let normalized = normalize_path(path);
        if self.visiting.contains(&normalized) {
            if let LoadOrigin::Import(from_path, spec, span) = origin {
                self.diagnostics.push(ModuleDiagnostic {
                    path: from_path.to_path_buf(),
                    diagnostic: Diagnostic::error(
                        "M003",
                        format!("circular module import involving '{spec}'"),
                        span,
                    ),
                });
            }
            return;
        }
        if self.visited.contains(&normalized) {
            return;
        }
        if depth > MAX_MODULE_IMPORT_DEPTH {
            self.reject_budget(
                origin,
                &normalized,
                format!("module import depth exceeds {MAX_MODULE_IMPORT_DEPTH}"),
            );
            return;
        }
        if self.source_paths.len() >= MAX_MODULE_COUNT {
            self.reject_budget(
                origin,
                &normalized,
                format!("module count exceeds {MAX_MODULE_COUNT}"),
            );
            return;
        }

        let text = match loader(&normalized) {
            Ok(text) => text,
            Err(error) => {
                let (diag_path, span, message) = match origin {
                    LoadOrigin::Import(from_path, spec, span) => (
                        from_path.to_path_buf(),
                        span,
                        format!("failed to load module '{spec}': {error}"),
                    ),
                    LoadOrigin::Export(alias) => (
                        normalized.clone(),
                        Span::new(0, 0),
                        format!("failed to load exported module '{alias}': {error}"),
                    ),
                    LoadOrigin::Entry => (
                        normalized.clone(),
                        Span::new(0, 0),
                        format!("failed to load entry module: {error}"),
                    ),
                };
                self.diagnostics.push(ModuleDiagnostic {
                    path: diag_path,
                    diagnostic: Diagnostic::error("M002", message, span),
                });
                return;
            }
        };
        if self.total_source_bytes.saturating_add(text.len()) > MAX_TOTAL_SOURCE_BYTES {
            self.reject_budget(
                origin,
                &normalized,
                format!("total module source exceeds {MAX_TOTAL_SOURCE_BYTES} bytes"),
            );
            return;
        }
        self.total_source_bytes = self.total_source_bytes.saturating_add(text.len());

        let source = SourceId(self.source_paths.len() as u32);
        self.source_paths.push(normalized.clone());
        self.visiting.insert(normalized.clone());
        let (parsed, generics) = match parse_cache.as_deref_mut() {
            Some(cache) => cache.parse(&normalized, &text),
            None => parse_module(&text),
        };
        for diagnostic in &parsed.diagnostics {
            self.diagnostics.push(ModuleDiagnostic {
                path: normalized.clone(),
                diagnostic: diagnostic.clone(),
            });
        }

        let mut resolved_imports = Vec::with_capacity(parsed.program.imports.len());
        for import in &parsed.program.imports {
            if import.path.is_empty() {
                self.diagnostics.push(ModuleDiagnostic {
                    path: normalized.clone(),
                    diagnostic: Diagnostic::error(
                        "M001",
                        "import path cannot be empty",
                        import.path_span,
                    ),
                });
                resolved_imports.push(None);
                continue;
            }
            let target = match self.project.resolve(&normalized, &import.path) {
                Ok(path) => path,
                Err(message) => {
                    self.diagnostics.push(ModuleDiagnostic {
                        path: normalized.clone(),
                        diagnostic: Diagnostic::error("M011", message, import.path_span),
                    });
                    resolved_imports.push(None);
                    continue;
                }
            };
            self.load_recursive(
                &target,
                LoadOrigin::Import(&normalized, &import.path, import.path_span),
                depth + 1,
                loader,
                parse_cache,
            );
            if self.modules.contains_key(&target) {
                resolved_imports.push(Some(target));
            } else {
                resolved_imports.push(None);
            }
        }

        self.visiting.remove(&normalized);
        self.visited.insert(normalized.clone());
        self.order.push(normalized.clone());
        self.modules.insert(
            normalized.clone(),
            LoadedModule {
                path: normalized,
                source,
                text,
                parsed,
                generics,
                implicit: Vec::new(),
                bindings: HashMap::new(),
                import_error: false,
                rank: self.order.len(),
                resolved_imports,
            },
        );
    }
}

fn collect_exports(program: &Program) -> HashMap<String, (ExportKind, bool, Span)> {
    let mut exports = HashMap::new();
    for (index, decl) in program.consts.iter().enumerate() {
        exports.entry(decl.name.text.clone()).or_insert((
            ExportKind::Const(index),
            decl.is_pub,
            decl.name.span,
        ));
    }
    for (index, decl) in program.type_aliases.iter().enumerate() {
        exports.entry(decl.name.text.clone()).or_insert((
            ExportKind::TypeAlias(index),
            decl.is_pub,
            decl.name.span,
        ));
    }
    for (index, decl) in program.structs.iter().enumerate() {
        exports.entry(decl.name.text.clone()).or_insert((
            ExportKind::Struct(index),
            decl.is_pub,
            decl.name.span,
        ));
    }
    for (index, decl) in program.enums.iter().enumerate() {
        exports.entry(decl.name.text.clone()).or_insert((
            ExportKind::Enum(index),
            decl.is_pub,
            decl.name.span,
        ));
    }
    for (index, decl) in program.services.iter().enumerate() {
        exports.entry(decl.name.text.clone()).or_insert((
            ExportKind::Service(index),
            decl.is_pub,
            decl.name.span,
        ));
    }
    for (index, func) in program.functions.iter().enumerate() {
        exports.entry(func.name.text.clone()).or_insert((
            ExportKind::Function(index),
            func.is_pub,
            func.name.span,
        ));
    }
    for (index, actor) in program.actors.iter().enumerate() {
        exports.entry(actor.name.text.clone()).or_insert((
            ExportKind::Actor(index),
            actor.is_pub,
            actor.name.span,
        ));
    }
    for (index, sup) in program.supervisors.iter().enumerate() {
        exports.entry(sup.name.text.clone()).or_insert((
            ExportKind::Supervisor(index),
            sup.is_pub,
            sup.name.span,
        ));
    }
    exports
}

fn append_analysis_diagnostics(
    output: &mut Vec<ModuleDiagnostic>,
    analysis: Analysis,
    fallback: &Path,
    source_paths: &[PathBuf],
) {
    for diagnostic in analysis.diagnostics {
        let path = diagnostic
            .source
            .and_then(|source| source_paths.get(source.0 as usize))
            .cloned()
            .unwrap_or_else(|| fallback.to_path_buf());
        output.push(ModuleDiagnostic { path, diagnostic });
    }
}
