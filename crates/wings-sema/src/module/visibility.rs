use super::*;
pub(super) fn build_visible_program(
    module: &LoadedModule,
    state: &LoaderState<'_>,
    definitions: &HashMap<String, DefId>,
) -> (Program, HashSet<String>, ProgramSources) {
    let mut program = module.parsed.program.clone();
    let mut sources = ProgramSources::local(&program, module.source);
    sources.order.insert(module.source, module.rank);
    let mut seen = HashSet::new();
    let mut queue = Vec::new();
    let mut layout_only = HashSet::new();
    for item in program.imports.iter().flat_map(|import| &import.items) {
        if let Some(binding) = module.bindings.get(&item.binding().text) {
            queue.push(binding.internal.as_str());
        }
    }
    queue.extend(module.implicit.iter().map(String::as_str));
    let direct = queue.len();
    let mut cursor = 0;
    while cursor < queue.len() {
        let name = queue[cursor];
        cursor += 1;
        let Some(&id) = definitions.get(name) else {
            continue;
        };
        if id.source == module.source || !seen.insert(id) {
            continue;
        }
        if cursor > direct {
            layout_only.insert(name.to_owned());
        }
        let owner = state.owner(id.source);
        sources.order.insert(id.source, owner.rank);
        queue.extend(
            owner
                .dependencies(id.kind, false)
                .into_iter()
                .map(|name| name.text.as_str()),
        );
        let origin = &owner.parsed.program;
        macro_rules! include_decl {
            ($field:ident, $index:expr) => {{
                program.$field.push(origin.$field[$index].clone());
                sources.$field.push(id.source);
            }};
        }
        match id.kind {
            ExportKind::Template(_) => {}
            ExportKind::Const(index) => include_decl!(consts, index),
            ExportKind::TypeAlias(index) => include_decl!(type_aliases, index),
            ExportKind::Struct(index) => include_decl!(structs, index),
            ExportKind::Enum(index) => include_decl!(enums, index),
            ExportKind::Service(index) => include_decl!(services, index),
            ExportKind::Function(index) => include_decl!(functions, index),
            ExportKind::Actor(index) => {
                include_decl!(actors, index);
                sources
                    .actor_functions
                    .push(vec![id.source; origin.actors[index].functions.len()]);
            }
            ExportKind::Supervisor(index) => include_decl!(supervisors, index),
        }
    }
    (program, layout_only, sources)
}

pub(super) fn merge_and_analyze(
    entry: &Path,
    order: &[PathBuf],
    modules: &HashMap<PathBuf, LoadedModule>,
    source_paths: &[PathBuf],
    diagnostics: &mut Vec<ModuleDiagnostic>,
) -> Option<Analysis> {
    let mut merged = Program::default();
    let mut sources = ProgramSources::default();
    for path in order {
        let module = &modules[path];
        let program = &module.parsed.program;
        sources.order.insert(module.source, module.rank);
        macro_rules! append {
            ($field:ident) => {
                merged.$field.extend_from_slice(&program.$field);
                sources
                    .$field
                    .extend(std::iter::repeat_n(module.source, program.$field.len()));
            };
        }
        append!(consts);
        append!(type_aliases);
        append!(structs);
        append!(enums);
        append!(services);
        append!(functions);
        append!(actors);
        append!(supervisors);
        sources.actor_functions.extend(
            program
                .actors
                .iter()
                .map(|actor| vec![module.source; actor.functions.len()]),
        );
    }
    let entry_module = modules.get(entry)?;
    let mut analysis = analyze_merged_parsed(
        Parse {
            program: merged,
            diagnostics: Vec::new(),
        },
        sources,
        entry_module.source,
    );
    for module in modules.values() {
        analysis
            .source_lines
            .insert(module.source, wings_source::line_starts(&module.text));
        if let Some(path) = source_paths.get(module.source.0 as usize) {
            analysis
                .source_files
                .insert(module.source, path.to_string_lossy().into_owned());
        }
    }
    if analysis.diagnostics.iter().any(Diagnostic::is_error) {
        append_analysis_diagnostics(diagnostics, analysis, entry, source_paths);
        return None;
    }
    Some(analysis)
}
