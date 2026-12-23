use std::collections::{BTreeMap, BTreeSet, HashMap};

use wings_abi::ValueType;
use wings_ir::{
    Comparison, ExternalActor, ExternalHandler, FormatPiece, Function, Handler, Instruction,
    MAX_OPERATIONS, Operation, Operator, Procedure, Program, Register,
};
use wings_sema::{Analysis, Type};
use wings_source::{SourceId, Span};
use wings_syntax::ast::{
    BinaryOperator, Block, Expr, ExprKind, InterpolatedPart, MatchArm, MatchPattern, Name,
    Statement,
};

mod assigned;
mod builtin_enums;
mod byte_frame;
mod byte_frame_ops;
mod coalesce;
mod collections;
mod conditions;
mod control;
mod effects;
mod enum_ops;
mod expr;
mod external;
mod format;
mod fusion;
mod indexed;
mod list;
mod map;
mod match_expand;
mod match_ops;
mod method;
mod propagate;
mod reachability;
#[cfg(test)]
mod signatures;
pub(crate) use reachability::{lower_app, retained};
mod schema;
mod sort;
mod stmt;
mod supervisor;
mod typed_json;

#[cfg(test)]
mod float_tests;
#[cfg(test)]
mod hostcall_tests;
#[cfg(test)]
mod lowering_tests;

use assigned::{collect_assigned_arm, collect_assigned_block, collect_assigned_expr};

use external::build_external_actors;
use schema::{EnumLayout, collect_actor_types, sema_type_to_value_type_mut};

pub fn lower(analysis: &Analysis) -> Result<Program, String> {
    if analysis.diagnostics.iter().any(|d| d.is_error()) {
        return Err("lowering requires a diagnostic-free analysis".into());
    }
    if analysis.parsed.program.actors.len() != 1 || !analysis.parsed.program.supervisors.is_empty()
    {
        return Err("single-actor build requires exactly one actor per source file".into());
    }
    lower_actor(analysis, 0, &[])
}

fn positional_parameter_name(name: &str, index: usize) -> String {
    if name == "_" {
        format!("$arg_{index}")
    } else {
        name.to_string()
    }
}

fn lower_actor(
    analysis: &Analysis,
    actor_idx: usize,
    external_actors: &[ExternalActor],
) -> Result<Program, String> {
    let actor = &analysis.parsed.program.actors[actor_idx];
    let sources = &analysis.sources;
    let actor_source = sources.actors.get(actor_idx).copied().unwrap_or_default();
    let resolved_states = &analysis.actor_states[actor_idx];
    let tables = &analysis.actor_tables[actor_idx];
    let (mut records, mut list_schemas, mut map_schemas, enums, mut opt_schemas) =
        collect_actor_types(tables)?;

    let state_fields: Vec<(String, ValueType)> = resolved_states
        .iter()
        .map(|(name, ty)| {
            Ok((
                name.clone(),
                sema_type_to_value_type_mut(
                    ty,
                    &mut records,
                    &mut list_schemas,
                    &mut map_schemas,
                    &mut opt_schemas,
                )?,
            ))
        })
        .collect::<Result<_, String>>()?;

    let (state_type, multi_state_schema) = match state_fields.as_slice() {
        [] => (ValueType::Unit, None),
        [(_, ty)] => (*ty, None),
        many => {
            let schema_idx = records.len() as u16;
            records.push(wings_abi::RecordSchema {
                name: "$State".into(),
                fields: many.to_vec(),
            });
            (ValueType::RecordRef(schema_idx), Some(schema_idx))
        }
    };

    let all_functions: Vec<(&wings_syntax::ast::Function, &wings_sema::FunctionSignature)> =
        analysis
            .parsed
            .program
            .functions
            .iter()
            .zip(&analysis.functions)
            .chain(actor.functions.iter().zip(&tables.functions))
            .collect();

    let functions: HashMap<&str, (usize, ValueType, Vec<ValueType>)> = all_functions
        .iter()
        .enumerate()
        .map(|(index, (function, signature))| {
            let ret = sema_type_to_value_type_mut(
                &signature.result,
                &mut records,
                &mut list_schemas,
                &mut map_schemas,
                &mut opt_schemas,
            )?;
            let params = signature
                .parameters
                .iter()
                .map(|(_, ty)| {
                    sema_type_to_value_type_mut(
                        ty,
                        &mut records,
                        &mut list_schemas,
                        &mut map_schemas,
                        &mut opt_schemas,
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok((function.name.text.as_str(), (index, ret, params)))
        })
        .collect::<Result<_, String>>()?;

    let mut procedures = Vec::new();
    for (index, (function, signature)) in all_functions.iter().enumerate() {
        let parameters = signature
            .parameters
            .iter()
            .enumerate()
            .map(|(index, (name, ty))| {
                Ok((
                    positional_parameter_name(name, index),
                    sema_type_to_value_type_mut(
                        ty,
                        &mut records,
                        &mut list_schemas,
                        &mut map_schemas,
                        &mut opt_schemas,
                    )?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let result_ty = sema_type_to_value_type_mut(
            &signature.result,
            &mut records,
            &mut list_schemas,
            &mut map_schemas,
            &mut opt_schemas,
        )?;
        let mut lowerer = Lowerer {
            source: analysis
                .sources
                .functions
                .get(index)
                .copied()
                .unwrap_or(analysis.sources.actors[actor_idx]),
            functions: functions.clone(),
            records: std::mem::take(&mut records),
            list_schemas: std::mem::take(&mut list_schemas),
            map_schemas: std::mem::take(&mut map_schemas),
            opt_schemas: std::mem::take(&mut opt_schemas),
            optional_expr_types: Some(&analysis.optional_expr_types),
            list_elem_types: Some(&analysis.list_elem_types),
            map_types: Some(&analysis.map_types),
            const_values: Some(&analysis.const_values),
            opaque_types: Some(&analysis.opaque_types),
            reply_inner_types: Some(&analysis.reply_inner_types),
            reply_expr_types: Some(&analysis.reply_expr_types),
            enums: Some(&enums),
            return_reply_ty: Some(result_ty),
            ..Lowerer::default()
        };
        if let Some(types) = analysis.instance_types.get(&function.name.text) {
            lowerer.optional_expr_types = Some(&types.optional_expr_types);
            lowerer.list_elem_types = Some(&types.list_elem_types);
            lowerer.map_types = Some(&types.map_types);
            lowerer.reply_inner_types = Some(&types.reply_inner_types);
            lowerer.reply_expr_types = Some(&types.reply_expr_types);
        }
        let state = lowerer.push(ValueType::Unit, Operation::Constant(0))?;
        lowerer.state_layout = StateLayout::Fixed(state);
        for (index, (name, ty)) in parameters.iter().enumerate() {
            let register = lowerer.push(*ty, Operation::Argument(index))?;
            if !name.starts_with('$') {
                lowerer.bindings.insert(name.clone(), register);
            }
        }
        let reply = lowerer.block(&function.body)?;
        let reply = lowerer.coerce_value(reply, result_ty)?;
        records = lowerer.records;
        list_schemas = lowerer.list_schemas;
        map_schemas = lowerer.map_schemas;
        opt_schemas = lowerer.opt_schemas;
        procedures.push(Procedure {
            name: function.name.text.clone(),
            parameters,
            result: result_ty,
            function: Function {
                instructions: lowerer.instructions,
                state,
                reply,
            },
        });
    }

    let handler_ids: HashMap<&str, usize> = actor
        .handlers
        .iter()
        .enumerate()
        .map(|(index, handler)| (handler.name.text.as_str(), index))
        .collect();

    let init_source_params: Vec<(String, ValueType)> = tables
        .init_parameters
        .iter()
        .enumerate()
        .map(|(index, (name, ty))| {
            Ok((
                positional_parameter_name(name, index),
                sema_type_to_value_type_mut(
                    ty,
                    &mut records,
                    &mut list_schemas,
                    &mut map_schemas,
                    &mut opt_schemas,
                )?,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let init_expanded = init_source_params
        .iter()
        .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
    let mut init_lowerer = Lowerer {
        source: analysis.sources.actors[actor_idx],
        functions: functions.clone(),
        records: std::mem::take(&mut records),
        list_schemas: std::mem::take(&mut list_schemas),
        map_schemas: std::mem::take(&mut map_schemas),
        opt_schemas: std::mem::take(&mut opt_schemas),
        optional_expr_types: Some(&analysis.optional_expr_types),
        list_elem_types: Some(&analysis.list_elem_types),
        map_types: Some(&analysis.map_types),
        const_values: Some(&analysis.const_values),
        opaque_types: Some(&analysis.opaque_types),
        reply_inner_types: Some(&analysis.reply_inner_types),
        reply_expr_types: Some(&analysis.reply_expr_types),
        enums: Some(&enums),
        handlers: handler_ids.clone(),
        ..Lowerer::default()
    };
    let mut init_parameters = Vec::new();
    let mut init_nodes = 0usize;
    for (name, ty) in &init_source_params {
        let register = init_lowerer.message_parameter(
            *ty,
            name,
            init_expanded,
            &mut init_parameters,
            &mut init_nodes,
        )?;
        if !name.starts_with('$') {
            init_lowerer.bindings.insert(name.clone(), register);
        }
    }
    let init_source_parameters =
        init_expanded.then(|| init_source_params.iter().map(|(_, ty)| *ty).collect());
    let initial_state = match (actor.states.as_slice(), multi_state_schema) {
        ([], None) => init_lowerer.push(ValueType::Unit, Operation::Constant(0))?,
        ([single], None) => {
            let reg = init_lowerer.expression(&single.default)?;
            init_lowerer.coerce_value(reg, state_type)?
        }
        (many, Some(schema)) => {
            let mut init_args = Vec::with_capacity(many.len());
            for (state_decl, (_, field_ty)) in many.iter().zip(&state_fields) {
                let reg = init_lowerer.expression(&state_decl.default)?;
                let reg = init_lowerer.coerce_value(reg, *field_ty)?;
                if state_decl.name.text != "_" {
                    init_lowerer
                        .bindings
                        .insert(state_decl.name.text.clone(), reg);
                }
                init_args.push(reg);
            }
            init_lowerer.push(
                ValueType::RecordRef(schema),
                Operation::RecordNew {
                    schema,
                    arguments: init_args,
                },
            )?
        }
        _ => unreachable!(),
    };
    let initial_reply = init_lowerer.push(ValueType::Unit, Operation::Constant(0))?;
    records = init_lowerer.records;
    list_schemas = init_lowerer.list_schemas;
    map_schemas = init_lowerer.map_schemas;
    opt_schemas = init_lowerer.opt_schemas;
    let initializer = Function {
        instructions: init_lowerer.instructions,
        state: initial_state,
        reply: initial_reply,
    };

    let mut handlers = Vec::new();
    for (handler, signature) in actor.handlers.iter().zip(&tables.handlers) {
        if signature.parameters.len() > 64 {
            return Err("too many parameters: message exceeds 64 source parameters".into());
        }
        let builtin_enums::HandlerParamBridge {
            source_parameters,
            context_types,
            reply_bridge,
            monitor_bridge,
        } = builtin_enums::resolve_handler_params(
            signature,
            &mut records,
            &mut list_schemas,
            &mut map_schemas,
            &mut opt_schemas,
        )?;
        let reply_ty = signature
            .reply
            .as_ref()
            .map(|ty| {
                sema_type_to_value_type_mut(
                    ty,
                    &mut records,
                    &mut list_schemas,
                    &mut map_schemas,
                    &mut opt_schemas,
                )
            })
            .transpose()?;
        let mut lowerer = Lowerer {
            source: analysis.sources.actors[actor_idx],
            actor_name: actor.name.text.as_str(),
            external_actors,
            target_actors: Some(&analysis.target_actors),
            optional_expr_types: Some(&analysis.optional_expr_types),
            list_elem_types: Some(&analysis.list_elem_types),
            map_types: Some(&analysis.map_types),
            const_values: Some(&analysis.const_values),
            opaque_types: Some(&analysis.opaque_types),
            reply_inner_types: Some(&analysis.reply_inner_types),
            reply_expr_types: Some(&analysis.reply_expr_types),
            functions: functions.clone(),
            records: std::mem::take(&mut records),
            list_schemas: std::mem::take(&mut list_schemas),
            map_schemas: std::mem::take(&mut map_schemas),
            opt_schemas: std::mem::take(&mut opt_schemas),
            enums: Some(&enums),
            handlers: handler_ids.clone(),
            init_param_types: init_parameters.iter().map(|(_, ty)| *ty).collect(),
            return_reply_ty: Some(reply_ty.unwrap_or(ValueType::Unit)),
            ..Lowerer::default()
        };
        let raw_state = lowerer.push(state_type, Operation::State)?;
        let mut initial_state_regs = Vec::new();
        match (state_fields.as_slice(), multi_state_schema) {
            ([], None) => {
                lowerer.state_layout = StateLayout::Fixed(raw_state);
            }
            ([(name, _)], None) => {
                lowerer.bindings.insert(name.clone(), raw_state);
                lowerer.state_layout = StateLayout::Single(name.clone());
            }
            (many, Some(schema)) => {
                for (field_idx, (name, ty)) in many.iter().enumerate() {
                    let field_reg = lowerer.push(
                        *ty,
                        Operation::RecordField {
                            value: raw_state,
                            field: field_idx,
                        },
                    )?;
                    lowerer.bindings.insert(name.clone(), field_reg);
                    initial_state_regs.push(field_reg);
                }
                lowerer.state_layout = StateLayout::Multi {
                    schema,
                    fields: many.iter().map(|(n, _)| n.clone()).collect(),
                    initial_regs: initial_state_regs.clone(),
                    raw_state,
                };
            }
            _ => unreachable!(),
        }

        let expanded = source_parameters
            .iter()
            .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
        let completion =
            if signature.kind == wings_sema::HandlerKind::Reply && source_parameters.len() >= 3 {
                match source_parameters[2].1 {
                    ValueType::RecordRef(index)
                        if source_parameters[0].1 == ValueType::RequestId
                            && source_parameters[1].1 == ValueType::Int =>
                    {
                        Some(ValueType::RecordRef(index))
                    }
                    _ => None,
                }
            } else {
                None
            };

        let mut parameters = Vec::new();
        let mut nodes = 0;
        let mut param_regs = Vec::with_capacity(source_parameters.len());
        for (index, (name, ty)) in source_parameters.iter().enumerate() {
            if completion.is_some() && (index == 2 || index == 3) {
                nodes = 0;
            }
            let register =
                lowerer.message_parameter(*ty, name, expanded, &mut parameters, &mut nodes)?;
            param_regs.push(register);
            if !name.starts_with('$') {
                lowerer.bindings.insert(name.clone(), register);
            }
        }
        if let Some((res_name, inner_vty)) = reply_bridge {
            let synth =
                lowerer.synthesize_reply_from_status(param_regs[1], param_regs[2], inner_vty)?;
            if !res_name.starts_with("$arg_") {
                lowerer.bindings.insert(res_name, synth);
            }
        }
        if let Some(reason_name) = monitor_bridge {
            let synth = lowerer.synthesize_exit_reason_from_code(param_regs[1])?;
            if !reason_name.starts_with('$') {
                lowerer.bindings.insert(reason_name, synth);
            }
        }

        let reply = lowerer.block(&handler.body)?;
        let reply = lowerer.coerce_value(reply, reply_ty.unwrap_or(ValueType::Unit))?;

        let final_state = lowerer.build_current_state()?;
        records = lowerer.records;
        list_schemas = lowerer.list_schemas;
        map_schemas = lowerer.map_schemas;
        opt_schemas = lowerer.opt_schemas;

        handlers.push(Handler {
            name: handler.name.text.clone(),
            public: signature.is_pub,
            source_line: analysis.line_number(actor_source, handler.span.start),
            kind: schema::abi_handler_kind(signature.kind),
            parameters,
            source_parameters: (expanded && signature.kind != wings_sema::HandlerKind::Reply)
                .then(|| source_parameters.iter().map(|(_, ty)| *ty).collect()),
            context: context_types,
            reply: reply_ty,
            completion,
            function: Function {
                instructions: lowerer.instructions,
                state: final_state,
                reply,
            },
        });
    }

    let program = Program {
        native: tables.native.clone(),
        capabilities: tables.capabilities.keys().cloned().collect(),
        records,
        list_schemas,
        map_schemas,
        external_actors: external_actors.to_vec(),
        name: actor.name.text.clone(),
        state: state_type,
        init_parameters,
        init_source_parameters,
        initializer,
        functions: procedures,
        handlers,
        supervisor: None,
    };
    program.validate()?;
    Ok(program)
}

#[derive(Default)]
enum StateLayout {
    #[default]
    None,
    Fixed(Register),
    Single(String),
    Multi {
        schema: u16,
        fields: Vec<String>,
        initial_regs: Vec<Register>,
        raw_state: Register,
    },
}

struct LoopContext {
    carried_keys: Vec<String>,
    empty_dummy: Option<Register>,
    shadow_depth: usize,
}

type MapTypeTable = HashMap<(SourceId, Span), (Type, Type)>;

#[derive(Default)]
struct Lowerer<'program> {
    source: SourceId,
    actor_name: &'program str,
    external_actors: &'program [ExternalActor],
    target_actors: Option<&'program HashMap<(SourceId, Span), String>>,
    optional_expr_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    list_elem_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    map_types: Option<&'program MapTypeTable>,
    const_values: Option<&'program HashMap<String, wings_sema::ConstValue>>,
    opaque_types: Option<&'program std::collections::HashSet<String>>,
    reply_inner_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    reply_expr_types: Option<&'program HashMap<(SourceId, Span), Type>>,
    records: Vec<wings_abi::RecordSchema>,
    list_schemas: Vec<ValueType>,
    map_schemas: Vec<wings_abi::MapSchema>,
    opt_schemas: Vec<(ValueType, u16)>,
    init_param_types: Vec<ValueType>,
    enums: Option<&'program HashMap<String, EnumLayout>>,
    bindings: BTreeMap<String, Register>,
    shadow_scopes: Vec<BTreeMap<String, Option<Register>>>,
    instructions: Vec<Instruction>,
    functions: HashMap<&'program str, (usize, ValueType, Vec<ValueType>)>,
    expression_depth: usize,
    handlers: HashMap<&'program str, usize>,
    temp_counter: usize,
    diverging: std::collections::HashSet<Register>,
    diverging_branch_inputs: HashMap<Register, (Register, Register)>,
    null_regs: std::collections::HashSet<Register>,
    expected_map_type: Option<ValueType>,
    return_reply_ty: Option<ValueType>,
    state_layout: StateLayout,
    loop_stack: Vec<LoopContext>,
}

impl Lowerer<'_> {
    fn fresh_temp(&mut self, prefix: &str) -> String {
        let id = self.temp_counter;
        self.temp_counter += 1;
        format!("${prefix}_{id}")
    }

    fn push(&mut self, ty: ValueType, operation: Operation) -> Result<Register, String> {
        if self.instructions.len() >= MAX_OPERATIONS {
            return Err("single-actor build exceeds 4096 operations per entry".into());
        }
        let register = self.instructions.len();
        self.instructions.push(Instruction { ty, operation });
        Ok(register)
    }

    fn pop_shadow_scope(&mut self) {
        if let Some(scope) = self.shadow_scopes.pop() {
            for (name, previous) in scope {
                match previous {
                    Some(reg) => {
                        self.bindings.insert(name, reg);
                    }
                    None => {
                        self.bindings.remove(&name);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
