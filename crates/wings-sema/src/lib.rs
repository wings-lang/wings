use std::collections::{HashMap, HashSet};

use wings_source::{Diagnostic, MAX_DIAGNOSTICS, SourceId, Span};
use wings_syntax::ast::{
    AssignTarget, BinaryOperator, Block, EnumPatternArgs, Expr, ExprKind, InterpolatedPart,
    MatchArm, MatchPattern, Name, Statement, TypeExpr, TypeKind,
};

mod builtin_enums;
mod builtins;
mod calls;
mod collections;
mod const_eval;
mod const_eval_ops;
mod decl;
mod decl_enum;
mod effect_diagnostics;
pub mod effects_summary;
mod exhaustiveness;
mod exhaustiveness_int;
mod expr;
mod expr_binary;
mod expr_effects;
mod expr_enum;
mod expr_list;
mod expr_map;
mod handle_diagnostics;
mod infer;
mod init;
mod loop_labels;
mod message_nodes;
mod model;
pub mod module;
mod module_support;
mod names;
mod native;
pub mod operations;
mod pattern;
mod pattern_bytes;
mod pattern_compound;
mod pattern_key;
pub mod project;
pub mod service_contract;
mod source_map;
mod stmt;
mod supervisor;
mod supervisor_dynamic;
mod types;

pub const MAX_RECORD_FIELDS: usize = 16;

pub use effects_summary::{
    EffectKind, EffectSite, ErrorPathKind, ErrorPathSite, HandlerEffectSummary, summarize_analysis,
};
pub use module::{ModuleAnalysis, ModuleDiagnostic, analyze_file, analyze_file_with};
pub use names::{is_pascal_case, is_snake_case, is_upper_snake_case};
pub use source_map::ProgramSources;
use source_map::SourceContext;
pub use types::BUILTIN_TYPES;
pub use wings_stdlib as stdlib;

pub use model::{
    ActorTables, Analysis, ChildRestart, ConstValue, DynamicChildSchema, EnumSchema,
    EnumVariantFieldsSchema, EnumVariantSchema, FunctionSignature, HandlerKind, HandlerSignature,
    OpaqueRepr, Reference, StructSchema, SupervisorChildSchema, SupervisorSchema,
    SupervisorStrategy, Symbol, SymbolKind, Type, TypeDeclKind,
};
type HandlerTriple = (Vec<(String, Type, Span)>, Option<Type>);

use module_support::ModuleVisibility;

pub fn analyze(text: &str) -> Analysis {
    let parsed = infer::parse(text);
    let counts = model::declaration_counts(&parsed.program);
    let mut analysis = analyze_parsed(parsed, text.len(), counts.0, counts.1, counts.2);
    analysis
        .source_lines
        .insert(SourceId(0), wings_source::line_starts(text));
    analysis
}

pub(crate) fn analyze_parsed(
    parsed: wings_syntax::Parse,
    file_len: usize,
    local_actor_count: usize,
    local_supervisor_count: usize,
    local_function_count: usize,
) -> Analysis {
    analyze_parsed_with_context(
        parsed,
        file_len,
        local_actor_count,
        local_supervisor_count,
        local_function_count,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_module_parsed(
    parsed: wings_syntax::Parse,
    file_len: usize,
    local_actor_count: usize,
    local_supervisor_count: usize,
    local_function_count: usize,
    visibility: ModuleVisibility,
    sources: ProgramSources,
    fallback: SourceId,
) -> Analysis {
    analyze_parsed_with_context(
        parsed,
        file_len,
        local_actor_count,
        local_supervisor_count,
        local_function_count,
        Some(visibility),
        Some(SourceContext {
            program: sources,
            fallback,
        }),
    )
}

pub(crate) fn analyze_merged_parsed(
    parsed: wings_syntax::Parse,
    sources: ProgramSources,
    fallback: SourceId,
) -> Analysis {
    let (actor_count, sup_count, function_count) = model::declaration_counts(&parsed.program);
    analyze_parsed_with_context(
        parsed,
        0,
        actor_count,
        sup_count,
        function_count,
        None,
        Some(SourceContext {
            program: sources,
            fallback,
        }),
    )
}

fn analyze_parsed_with_context(
    parsed: wings_syntax::Parse,
    file_len: usize,
    local_actor_count: usize,
    local_supervisor_count: usize,
    local_function_count: usize,
    visibility: Option<ModuleVisibility>,
    source_context: Option<SourceContext>,
) -> Analysis {
    let file_span = Span::new(0, file_len);
    let current_source = source_context.as_ref().map(|context| context.fallback);
    let source_map = source_context.map(|context| context.program);
    let mut checker = Checker {
        diagnostics: parsed.diagnostics.clone(),
        instance_types: HashMap::new(),
        symbols: Vec::new(),
        references: Vec::new(),
        actor_symbols: HashMap::new(),
        actor_init_params: HashMap::new(),
        actor_handlers: HashMap::new(),
        actor_structs: HashMap::new(),
        actor_enums: HashMap::new(),
        target_actors: HashMap::new(),
        actor_targets: Default::default(),
        optional_expr_types: HashMap::new(),
        builtin_calls: HashMap::new(),
        list_elem_types: HashMap::new(),
        map_types: HashMap::new(),
        const_symbols: HashMap::new(),
        const_values: HashMap::new(),
        pending_type_aliases: HashMap::new(),
        resolving_type_aliases: HashSet::new(),
        type_aliases: HashMap::new(),
        opaque_types: HashMap::new(),
        reply_inner_types: HashMap::new(),
        reply_expr_types: HashMap::new(),
        handle_cancel_kinds: HashMap::new(),
        current_actor: String::new(),
        capabilities: Default::default(),
        native: Default::default(),
        functions: HashMap::new(),
        function_scopes: HashMap::new(),
        current_call_targets: Vec::new(),
        handlers: HashMap::new(),
        effects_allowed: false,
        in_one_way_handler: false,
        in_state_initializer: false,
        in_supervisor_child_arg: false,
        in_guard: false,
        current_return_type: None,
        loop_labels: Vec::new(),
        structs: HashMap::new(),
        enums: HashMap::new(),
        shorthand_spans: HashSet::new(),
        mutable_symbols: HashSet::new(),
        expr_depth: 0,
        visibility,
        enforce_type_names: false,
        source_map,
        current_source,
    };
    let mut actor_names = HashMap::new();
    for (actor_index, actor) in parsed.program.actors.iter().enumerate() {
        checker.set_actor_source(actor_index);
        if !actor.name.text.is_empty() && !is_pascal_case(&actor.name.text) {
            checker.error("T020", "actor names must use PascalCase", actor.name.span);
        }
        let before = checker.symbols.len();
        checker.bind(
            &actor.name,
            SymbolKind::Actor,
            Type::ActorPid(actor.name.text.clone()),
            file_span,
            &mut actor_names,
        );
        if checker.symbols.len() != before {
            checker
                .actor_symbols
                .insert(actor.name.text.clone(), before);
        }
    }
    for (sup_index, sup) in parsed.program.supervisors.iter().enumerate() {
        checker.set_supervisor_source(sup_index);
        if !sup.name.text.is_empty() && !is_pascal_case(&sup.name.text) {
            checker.error(
                "T020",
                "supervisor names must use PascalCase",
                sup.name.span,
            );
        }
        let before = checker.symbols.len();
        checker.bind(
            &sup.name,
            SymbolKind::Actor,
            Type::ActorPid(sup.name.text.clone()),
            file_span,
            &mut actor_names,
        );
        if checker.symbols.len() != before {
            checker.actor_symbols.insert(sup.name.text.clone(), before);
        }
    }

    checker.register_type_alias_decls(&parsed.program, file_span);
    let top_order = checker.register_top_level_types(&parsed.program, file_span);
    checker.resolve_all_type_aliases(&parsed.program);
    checker.register_consts(&parsed.program, file_span);
    let global_structs = checker.structs.clone();
    let global_enums = checker.enums.clone();

    checker.effects_allowed = false;
    let (top_functions, top_fn_edges) = checker.check_function_group(
        &parsed.program.functions,
        local_function_count,
        file_span,
        0,
        &[],
        None,
    );
    let top_fn_map = checker.functions.clone();

    // Pre-pass: resolve per-actor structs/enums and handler signatures across all actors
    type PrecomputedActor = (
        HashMap<String, usize>,
        Vec<HandlerTriple>,
        StructMap,
        EnumMap,
    );
    let mut precomputed_handlers: Vec<PrecomputedActor> =
        Vec::with_capacity(parsed.program.actors.len());
    let mut actor_tables: Vec<ActorTables> = Vec::with_capacity(parsed.program.actors.len());

    for (actor_index, actor) in parsed.program.actors.iter().enumerate() {
        checker.set_actor_source(actor_index);
        checker.set_type_context(actor_index < local_actor_count);
        let diag_checkpoint = checker.diagnostics.len();
        checker.current_actor = actor.name.text.clone();
        let local_order =
            checker.register_actor_types(&parsed.program, actor, &global_structs, &global_enums);

        let init_params = checker.check_actor_init_params(actor);

        let mut handler_names = HashMap::new();
        let mut handler_types = Vec::new();
        let mut handler_map = HashMap::new();
        for handler in &actor.handlers {
            if !handler.name.text.is_empty() && !is_snake_case(&handler.name.text) {
                checker.error(
                    "T020",
                    "handler names must use snake_case",
                    handler.name.span,
                );
            }
            let mut parameters = Vec::new();
            if handler.parameters.len() > 64 {
                checker.error(
                    "T016",
                    "too many parameters: message exceeds 64 parameters",
                    handler.name.span,
                );
            }
            for parameter in &handler.parameters {
                if !parameter.name.text.is_empty() && !is_snake_case(&parameter.name.text) {
                    checker.error(
                        "T020",
                        "parameter names must use snake_case",
                        parameter.name.span,
                    );
                }
                parameters.push((
                    parameter.name.text.clone(),
                    checker.resolve_type(&parameter.ty),
                    parameter.ty.span,
                ));
            }
            let reply = handler
                .reply_type
                .as_ref()
                .map(|ty| (checker.resolve_type(ty), ty.span));

            checker.check_handler_signature(handler, &parameters, reply.as_ref());

            let message_ty = Type::Message {
                parameters: parameters
                    .iter()
                    .map(|(name, ty, _)| (name.clone(), ty.clone()))
                    .collect(),
                reply: reply.as_ref().map(|(ty, _)| Box::new(ty.clone())),
                kind: handler.kind,
                is_pub: handler.is_pub,
            };
            let before = checker.symbols.len();
            checker.bind(
                &handler.name,
                SymbolKind::Handler,
                message_ty,
                actor.span,
                &mut handler_names,
            );
            if checker.symbols.len() != before {
                handler_map.insert(handler.name.text.clone(), before);
            }
            handler_types.push((parameters, reply.map(|(ty, _)| ty)));
        }
        if !actor.name.text.is_empty() && !checker.actor_handlers.contains_key(&actor.name.text) {
            checker
                .actor_handlers
                .insert(actor.name.text.clone(), handler_map.clone());
        }
        let structs = parsed
            .program
            .structs
            .iter()
            .chain(actor.structs.iter())
            .map(|decl| StructSchema {
                name: decl.name.text.clone(),
                fields: checker
                    .structs
                    .get(&decl.name.text)
                    .map(|(_, fields)| fields.clone())
                    .unwrap_or_default(),
            })
            .collect();
        let enums = parsed
            .program
            .enums
            .iter()
            .chain(actor.enums.iter())
            .map(|decl| {
                let entry = checker.enums.get(&decl.name.text);
                EnumSchema {
                    name: decl.name.text.clone(),
                    repr: entry.and_then(|e| e.repr),
                    variants: entry.map(|e| e.variants.clone()).unwrap_or_default(),
                }
            })
            .collect();
        let mut type_order = Vec::with_capacity(top_order.len() + local_order.len());
        type_order.extend_from_slice(&top_order);
        type_order.extend_from_slice(&local_order);
        let handlers = actor
            .handlers
            .iter()
            .zip(&handler_types)
            .map(|(handler, (parameters, reply))| HandlerSignature {
                parameters: parameters
                    .iter()
                    .map(|(name, ty, _)| (name.clone(), ty.clone()))
                    .collect(),
                reply: reply.clone(),
                kind: handler.kind,
                is_pub: handler.is_pub,
            })
            .collect();
        actor_tables.push(ActorTables {
            init_parameters: init_params,
            structs,
            enums,
            type_order,
            handlers,
            ..ActorTables::default()
        });
        if actor_index >= local_actor_count {
            checker.diagnostics.truncate(diag_checkpoint);
        }
        precomputed_handlers.push((
            handler_map,
            handler_types,
            checker.structs.clone(),
            checker.enums.clone(),
        ));
    }

    let supervisor_schemas = checker.check_all_supervisors(
        &parsed.program,
        local_supervisor_count,
        &global_structs,
        &global_enums,
        &top_order,
    );

    let mut actor_states = Vec::with_capacity(parsed.program.actors.len());

    for (actor_index, (actor, (handler_map, handler_types, actor_own_structs, actor_own_enums))) in
        parsed
            .program
            .actors
            .iter()
            .zip(precomputed_handlers)
            .enumerate()
    {
        checker.set_actor_source(actor_index);
        if actor_index >= local_actor_count {
            actor_states.push(Vec::new());
            continue;
        }
        checker.set_type_context(true);
        checker.current_actor = actor.name.text.clone();
        checker.functions = top_fn_map.clone();
        checker.current_call_targets.clear();
        checker.handlers = handler_map;
        checker.effects_allowed = false;
        checker.structs = actor_own_structs;
        checker.enums = actor_own_enums;

        let (actor_fns, _) = checker.check_function_group(
            &actor.functions,
            actor.functions.len(),
            actor.span,
            top_fn_edges.len(),
            &top_fn_edges,
            Some(actor_index),
        );
        actor_tables[actor_index].functions = actor_fns;

        let (state_scope, resolved_states) =
            checker.check_actor_states(actor, &actor_tables[actor_index].init_parameters);
        actor_states.push(resolved_states);

        checker.capabilities.clear();
        actor_tables[actor_index].native = checker.check_native_libraries(&actor.native);
        checker.check_actor_handlers(
            actor,
            handler_types,
            &state_scope,
            &mut actor_tables[actor_index].handlers,
        );
        actor_tables[actor_index].targets = std::mem::take(&mut checker.actor_targets);
        actor_tables[actor_index].capabilities = std::mem::take(&mut checker.capabilities);
    }

    checker.check_supervisor_bodies(
        &parsed.program.supervisors,
        &supervisor_schemas,
        local_supervisor_count,
        &top_fn_map,
        &global_structs,
        &global_enums,
    );

    checker
        .references
        .sort_by_key(|reference| (reference.span.start, reference.span.end));

    Analysis {
        instance_types: checker.instance_types,
        actor_exports: parsed
            .program
            .actors
            .iter()
            .filter(|actor| actor.is_pub)
            .map(|actor| (actor.name.text.clone(), actor.name.text.clone()))
            .collect(),
        sources: checker
            .source_map
            .unwrap_or_else(|| ProgramSources::local(&parsed.program, SourceId(0))),
        source_lines: HashMap::new(),
        source_files: HashMap::new(),
        root_sources: None,
        target: None,
        http_route: None,
        rpc: None,
        parsed,
        diagnostics: checker.diagnostics,
        symbols: checker.symbols,
        references: checker.references,
        shorthand_spans: checker.shorthand_spans,
        actor_states,
        actor_tables,
        supervisor_schemas,
        functions: top_functions,
        target_actors: checker.target_actors,
        optional_expr_types: checker.optional_expr_types,
        builtin_calls: checker.builtin_calls,
        list_elem_types: checker.list_elem_types,
        map_types: checker.map_types,
        const_values: checker.const_values,
        opaque_types: checker.opaque_types.keys().cloned().collect(),
        reply_inner_types: checker.reply_inner_types,
        reply_expr_types: checker.reply_expr_types,
        handle_cancel_kinds: checker.handle_cancel_kinds,
    }
}

type StructMap = HashMap<String, (usize, Vec<(String, Type)>)>;

#[derive(Clone)]
struct EnumEntry {
    symbol: usize,
    repr: Option<wings_syntax::ast::ByteIntWidth>,
    variant_symbols: HashMap<String, usize>,
    variants: Vec<EnumVariantSchema>,
}

type EnumMap = HashMap<String, EnumEntry>;

struct Checker {
    instance_types: HashMap<String, model::InstanceTypes>,
    diagnostics: Vec<Diagnostic>,
    symbols: Vec<Symbol>,
    references: Vec<Reference>,
    actor_symbols: HashMap<String, usize>,
    actor_init_params: HashMap<String, Vec<(String, Type)>>,
    actor_handlers: HashMap<String, HashMap<String, usize>>,
    actor_structs: HashMap<String, StructMap>,
    actor_enums: HashMap<String, EnumMap>,
    target_actors: HashMap<(SourceId, Span), String>,
    actor_targets: std::collections::BTreeSet<String>,
    optional_expr_types: HashMap<(SourceId, Span), Type>,
    builtin_calls: HashMap<(SourceId, Span), &'static stdlib::Builtin>,
    list_elem_types: HashMap<(SourceId, Span), Type>,
    map_types: HashMap<(SourceId, Span), (Type, Type)>,
    const_symbols: HashMap<String, usize>,
    const_values: HashMap<String, ConstValue>,
    pending_type_aliases: HashMap<String, (usize, usize, wings_syntax::ast::TypeAliasDecl)>,
    resolving_type_aliases: HashSet<String>,
    type_aliases: HashMap<String, (usize, Type)>,
    opaque_types: HashMap<String, (usize, SourceId, OpaqueRepr)>,
    reply_inner_types: HashMap<(SourceId, Span), Type>,
    reply_expr_types: HashMap<(SourceId, Span), Type>,
    handle_cancel_kinds: HashMap<(SourceId, Span), u8>,
    current_actor: String,
    capabilities: std::collections::BTreeMap<(String, bool), Span>,
    native: HashMap<(String, String), Vec<Type>>,
    functions: HashMap<String, (usize, usize)>,
    function_scopes: HashMap<usize, HashMap<String, usize>>,
    current_call_targets: Vec<usize>,
    handlers: HashMap<String, usize>,
    effects_allowed: bool,
    in_one_way_handler: bool,
    in_state_initializer: bool,
    in_supervisor_child_arg: bool,
    in_guard: bool,
    current_return_type: Option<Type>,
    loop_labels: Vec<Option<String>>,
    structs: StructMap,
    enums: EnumMap,
    shorthand_spans: HashSet<(usize, usize)>,
    mutable_symbols: HashSet<usize>,
    expr_depth: usize,
    visibility: Option<ModuleVisibility>,
    enforce_type_names: bool,
    source_map: Option<ProgramSources>,
    current_source: Option<SourceId>,
}
