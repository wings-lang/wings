use std::collections::HashMap;

use wings_abi::{
    ChildRestart, DynamicChildSpec, HandlerKind, MapSchema, RecordSchema, SupervisorChildSpec,
    SupervisorSpec, SupervisorStrategy, ValueType,
};
use wings_ir::{ExternalActor, Function, Handler, Operation, Procedure, Program};
use wings_sema::Analysis;
use wings_source::SourceId;

use crate::lower::{
    Lowerer, StateLayout,
    context::source_file_table,
    positional_parameter_name,
    schema::{EnumLayout, collect_type_tables, sema_type_to_value_type_mut},
};

type FunctionMap<'a> = HashMap<&'a str, (usize, ValueType, Vec<ValueType>)>;

struct SupervisorTables {
    records: Vec<RecordSchema>,
    list_schemas: Vec<ValueType>,
    map_schemas: Vec<MapSchema>,
    opt_schemas: Vec<(ValueType, u16)>,
}

impl SupervisorTables {
    fn value_type(&mut self, ty: &wings_sema::Type) -> Result<ValueType, String> {
        sema_type_to_value_type_mut(
            ty,
            &mut self.records,
            &mut self.list_schemas,
            &mut self.map_schemas,
            &mut self.opt_schemas,
        )
    }

    fn take_into(&mut self, lowerer: &mut Lowerer<'_>) {
        lowerer.records = std::mem::take(&mut self.records);
        lowerer.list_schemas = std::mem::take(&mut self.list_schemas);
        lowerer.map_schemas = std::mem::take(&mut self.map_schemas);
        lowerer.opt_schemas = std::mem::take(&mut self.opt_schemas);
    }

    fn restore_from(&mut self, lowerer: &mut Lowerer<'_>) {
        self.records = std::mem::take(&mut lowerer.records);
        self.list_schemas = std::mem::take(&mut lowerer.list_schemas);
        self.map_schemas = std::mem::take(&mut lowerer.map_schemas);
        self.opt_schemas = std::mem::take(&mut lowerer.opt_schemas);
    }
}

struct SupervisorEnv<'a> {
    analysis: &'a Analysis,
    sup_idx: usize,
    external_actors: &'a [ExternalActor],
    source_file_ids: &'a HashMap<SourceId, u32>,
    enums: &'a HashMap<String, EnumLayout>,
    functions: &'a FunctionMap<'a>,
    state_type: ValueType,
    multi_state_schema: Option<u16>,
}

impl<'a> SupervisorEnv<'a> {
    fn sup(&self) -> &'a wings_syntax::ast::Supervisor {
        &self.analysis.parsed.program.supervisors[self.sup_idx]
    }

    fn schema(&self) -> &'a wings_sema::SupervisorSchema {
        &self.analysis.supervisor_schemas[self.sup_idx]
    }

    fn sup_source(&self) -> SourceId {
        self.analysis.sources.supervisors[self.sup_idx]
    }

    fn lower_simple_request(
        &self,
        tables: &mut SupervisorTables,
        name: String,
        parameters: Vec<(String, ValueType)>,
        reply: ValueType,
        emit_reply: impl FnOnce(&mut Lowerer<'a>) -> Result<usize, String>,
    ) -> Result<Handler, String> {
        let mut lowerer = Lowerer::default();
        tables.take_into(&mut lowerer);
        lowerer.attach_source(self.analysis, self.sup_source(), self.source_file_ids);
        let state = lowerer.push(self.state_type, Operation::State)?;
        let reply_reg = emit_reply(&mut lowerer)?;
        tables.restore_from(&mut lowerer);
        Ok(Handler {
            name,
            public: true,
            source_line: None,
            kind: HandlerKind::Request,
            parameters,
            source_parameters: None,
            reply: Some(reply),
            completion: None,
            context: Vec::new(),
            function: Function {
                instructions: lowerer.instructions,
                state,
                reply: reply_reg,
            },
        })
    }
}

pub(crate) fn lower_supervisor(
    analysis: &Analysis,
    sup_idx: usize,
    external_actors: &[ExternalActor],
) -> Result<Program, String> {
    let sup = &analysis.parsed.program.supervisors[sup_idx];
    let schema = &analysis.supervisor_schemas[sup_idx];
    let (source_files, source_file_ids) = source_file_table(analysis);
    let (records, list_schemas, map_schemas, enums, opt_schemas) =
        collect_type_tables(&schema.structs, &schema.enums, &schema.type_order)?;
    let mut tables = SupervisorTables {
        records,
        list_schemas,
        map_schemas,
        opt_schemas,
    };

    let init_source_params: Vec<(String, ValueType)> = schema
        .init_parameters
        .iter()
        .enumerate()
        .map(|(index, (name, ty))| {
            Ok((
                positional_parameter_name(name, index),
                tables.value_type(ty)?,
            ))
        })
        .collect::<Result<Vec<_>, String>>()?;

    let (state_type, multi_state_schema) = match init_source_params.as_slice() {
        [] => (ValueType::Unit, None),
        [(_, ty)] => (*ty, None),
        many => {
            let schema_idx = tables.records.len() as u16;
            tables.records.push(RecordSchema {
                name: "$State".into(),
                fields: many.to_vec(),
            });
            (ValueType::RecordRef(schema_idx), Some(schema_idx))
        }
    };

    let functions: FunctionMap<'_> = analysis
        .parsed
        .program
        .functions
        .iter()
        .zip(&analysis.functions)
        .enumerate()
        .map(|(index, (function, signature))| {
            let ret = tables.value_type(&signature.result)?;
            let params = signature
                .parameters
                .iter()
                .map(|(_, ty)| tables.value_type(ty))
                .collect::<Result<Vec<_>, _>>()?;
            Ok((function.name.text.as_str(), (index, ret, params)))
        })
        .collect::<Result<_, String>>()?;

    let env = SupervisorEnv {
        analysis,
        sup_idx,
        external_actors,
        source_file_ids: &source_file_ids,
        enums: &enums,
        functions: &functions,
        state_type,
        multi_state_schema,
    };

    let procedures = lower_procedures(&env, &mut tables)?;
    let (init_parameters, init_source_parameters, initializer) =
        lower_initializer(&env, &init_source_params, &mut tables)?;

    let mut handlers = Vec::with_capacity(sup.children.len() * 2);
    lower_child_pid_handlers(&env, &mut tables, &mut handlers)?;
    let child_specs =
        lower_child_start_handlers(&env, &init_source_params, &mut tables, &mut handlers)?;
    let dynamic_spec = lower_dynamic_handlers(&env, &mut tables, &mut handlers)?;

    let spec = SupervisorSpec {
        strategy: match schema.strategy {
            wings_sema::SupervisorStrategy::OneForOne => SupervisorStrategy::OneForOne,
            wings_sema::SupervisorStrategy::OneForAll => SupervisorStrategy::OneForAll,
            wings_sema::SupervisorStrategy::RestForOne => SupervisorStrategy::RestForOne,
        },
        max_restarts: schema.max_restarts,
        within_ms: schema.within_ms,
        children: child_specs,
        dynamic: dynamic_spec,
    };

    let program = Program {
        source_files,
        native: vec![],
        capabilities: vec![],
        records: tables.records,
        list_schemas: tables.list_schemas,
        map_schemas: tables.map_schemas,
        external_actors: external_actors.to_vec(),
        name: sup.name.text.clone(),
        state: state_type,
        init_parameters,
        init_source_parameters,
        initializer,
        functions: procedures,
        handlers,
        supervisor: Some(spec),
    };
    program.validate()?;
    Ok(program)
}

fn convert_restart(restart: wings_sema::ChildRestart) -> ChildRestart {
    match restart {
        wings_sema::ChildRestart::Permanent => ChildRestart::Permanent,
        wings_sema::ChildRestart::Transient => ChildRestart::Transient,
        wings_sema::ChildRestart::Temporary => ChildRestart::Temporary,
    }
}

fn lower_procedures(
    env: &SupervisorEnv<'_>,
    tables: &mut SupervisorTables,
) -> Result<Vec<Procedure>, String> {
    let analysis = env.analysis;
    let mut procedures = Vec::new();
    for (index, (function, signature)) in analysis
        .parsed
        .program
        .functions
        .iter()
        .zip(&analysis.functions)
        .enumerate()
    {
        let parameters = signature
            .parameters
            .iter()
            .enumerate()
            .map(|(param_idx, (name, ty))| {
                Ok((
                    positional_parameter_name(name, param_idx),
                    tables.value_type(ty)?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let result_ty = tables.value_type(&signature.result)?;
        let mut lowerer = Lowerer {
            source: analysis.sources.functions[index],
            functions: env.functions.clone(),
            optional_expr_types: Some(&analysis.optional_expr_types),
            list_elem_types: Some(&analysis.list_elem_types),
            map_types: Some(&analysis.map_types),
            const_values: Some(&analysis.const_values),
            opaque_types: Some(&analysis.opaque_types),
            reply_inner_types: Some(&analysis.reply_inner_types),
            reply_expr_types: Some(&analysis.reply_expr_types),
            enums: Some(env.enums),
            return_reply_ty: Some(result_ty),
            ..Lowerer::default()
        };
        tables.take_into(&mut lowerer);
        lowerer.attach_source(
            analysis,
            analysis.sources.functions[index],
            env.source_file_ids,
        );
        let state = lowerer.push(ValueType::Unit, Operation::Constant(0))?;
        lowerer.state_layout = StateLayout::Fixed(state);
        for (param_idx, (name, ty)) in parameters.iter().enumerate() {
            let register = lowerer.push(*ty, Operation::Argument(param_idx))?;
            if !name.starts_with('$') {
                lowerer.bindings.insert(name.clone(), register);
            }
        }
        let reply = lowerer.block(&function.body)?;
        let reply = lowerer.coerce_value(reply, result_ty)?;
        tables.restore_from(&mut lowerer);
        procedures.push(Procedure {
            name: function.name.text.clone(),
            parameters,
            result: result_ty,
            function: Function {
                instructions: lowerer.instructions,
                state,
                reply,
            },
            source_line: None,
        });
    }
    Ok(procedures)
}

#[allow(clippy::type_complexity)]
fn lower_initializer(
    env: &SupervisorEnv<'_>,
    init_source_params: &[(String, ValueType)],
    tables: &mut SupervisorTables,
) -> Result<(Vec<(String, ValueType)>, Option<Vec<ValueType>>, Function), String> {
    // Initializer saves constructor parameters into supervisor state so every
    // child start/restart handler can re-evaluate child constructor args.
    let init_expanded = init_source_params
        .iter()
        .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
    let mut lowerer = Lowerer {
        functions: env.functions.clone(),
        const_values: Some(&env.analysis.const_values),
        opaque_types: Some(&env.analysis.opaque_types),
        enums: Some(env.enums),
        ..Lowerer::default()
    };
    tables.take_into(&mut lowerer);
    lowerer.attach_source(env.analysis, env.sup_source(), env.source_file_ids);
    let mut init_parameters = Vec::new();
    let mut init_nodes = 0usize;
    let mut param_regs = Vec::with_capacity(init_source_params.len());
    for (name, ty) in init_source_params {
        let reg = lowerer.message_parameter(
            *ty,
            name,
            init_expanded,
            &mut init_parameters,
            &mut init_nodes,
        )?;
        param_regs.push(reg);
    }
    let init_source_parameters =
        init_expanded.then(|| init_source_params.iter().map(|(_, ty)| *ty).collect());
    let initial_state = match (param_regs.as_slice(), env.multi_state_schema) {
        ([], None) => lowerer.push(ValueType::Unit, Operation::Constant(0))?,
        ([single], None) => *single,
        (many, Some(rec_schema)) => lowerer.push(
            ValueType::RecordRef(rec_schema),
            Operation::RecordNew {
                schema: rec_schema,
                arguments: many.to_vec(),
            },
        )?,
        _ => unreachable!(),
    };
    let initial_reply = lowerer.push(ValueType::Unit, Operation::Constant(0))?;
    tables.restore_from(&mut lowerer);
    let initializer = Function {
        instructions: lowerer.instructions,
        state: initial_state,
        reply: initial_reply,
    };
    Ok((init_parameters, init_source_parameters, initializer))
}

fn lower_child_pid_handlers(
    env: &SupervisorEnv<'_>,
    tables: &mut SupervisorTables,
    handlers: &mut Vec<Handler>,
) -> Result<(), String> {
    // 1. Public child PID query handlers (`on <child>() -> pid<Child>?`).
    for (child_idx, child) in env.sup().children.iter().enumerate() {
        handlers.push(env.lower_simple_request(
            tables,
            child.name.text.clone(),
            Vec::new(),
            ValueType::Pid,
            |lowerer| {
                lowerer.push(
                    ValueType::Pid,
                    Operation::SuperviseChildPid { child: child_idx },
                )
            },
        )?);
    }
    Ok(())
}

fn lower_child_start_handlers(
    env: &SupervisorEnv<'_>,
    init_source_params: &[(String, ValueType)],
    tables: &mut SupervisorTables,
    handlers: &mut Vec<Handler>,
) -> Result<Vec<SupervisorChildSpec>, String> {
    // 2. Internal supervisor child-start handlers invoked by the runtime.
    let analysis = env.analysis;
    let sup = env.sup();
    let schema = env.schema();
    let mut child_specs = Vec::with_capacity(sup.children.len());
    for (child_idx, (child, child_schema)) in sup.children.iter().zip(&schema.children).enumerate()
    {
        let target_actor_idx = env
            .external_actors
            .iter()
            .position(|ext| ext.name == child.actor.text)
            .ok_or_else(|| {
                format!(
                    "supervisor child '{}' references unknown actor '{}'",
                    child.name.text, child.actor.text
                )
            })?;
        let mut lowerer = Lowerer {
            source: env.sup_source(),
            actor_name: sup.name.text.as_str(),
            external_actors: env.external_actors,
            target_actors: Some(&analysis.target_actors),
            optional_expr_types: Some(&analysis.optional_expr_types),
            list_elem_types: Some(&analysis.list_elem_types),
            map_types: Some(&analysis.map_types),
            const_values: Some(&analysis.const_values),
            opaque_types: Some(&analysis.opaque_types),
            reply_inner_types: Some(&analysis.reply_inner_types),
            reply_expr_types: Some(&analysis.reply_expr_types),
            functions: env.functions.clone(),
            enums: Some(env.enums),
            return_reply_ty: Some(ValueType::Unit),
            ..Lowerer::default()
        };
        tables.take_into(&mut lowerer);
        lowerer.attach_source(analysis, env.sup_source(), env.source_file_ids);
        let raw_state = lowerer.push(env.state_type, Operation::State)?;
        lowerer.state_layout = StateLayout::Fixed(raw_state);
        bind_supervisor_state_params(
            &mut lowerer,
            raw_state,
            init_source_params,
            env.multi_state_schema,
        )?;
        let mut arg_regs = Vec::with_capacity(child.arguments.len());
        for arg in &child.arguments {
            arg_regs.push(lowerer.expression(arg)?);
        }
        let mut flattened = lowerer.message_arguments(arg_regs)?;
        let ext_init = &env.external_actors[target_actor_idx].init_parameters;
        for (reg, (_, expected_ty)) in flattened.iter_mut().zip(ext_init) {
            if matches!(
                expected_ty,
                ValueType::Int
                    | ValueType::Bool
                    | ValueType::Unit
                    | ValueType::Pid
                    | ValueType::BytesRef
                    | ValueType::StringRef
            ) {
                *reg = lowerer.coerce_value(*reg, *expected_ty)?;
            }
        }
        let _spawned = lowerer.push(
            ValueType::Unit,
            Operation::SuperviseSpawn {
                child: child_idx,
                actor: target_actor_idx,
                arguments: flattened,
            },
        )?;
        let reply = lowerer.push(ValueType::Unit, Operation::Constant(0))?;
        tables.restore_from(&mut lowerer);
        let start_handler = handlers.len() as u16;
        handlers.push(Handler {
            name: format!("$sup_start_{child_idx}"),
            public: false,
            source_line: None,
            kind: HandlerKind::Supervisor,
            parameters: Vec::new(),
            source_parameters: None,
            reply: None,
            completion: None,
            context: Vec::new(),
            function: Function {
                instructions: lowerer.instructions,
                state: raw_state,
                reply,
            },
        });
        child_specs.push(SupervisorChildSpec {
            name: child_schema.name.clone(),
            actor: child_schema.actor.clone(),
            restart: convert_restart(child_schema.restart),
            start_handler,
        });
    }
    Ok(child_specs)
}

fn bind_supervisor_state_params(
    lowerer: &mut Lowerer<'_>,
    raw_state: usize,
    init_source_params: &[(String, ValueType)],
    multi_state_schema: Option<u16>,
) -> Result<(), String> {
    match (init_source_params, multi_state_schema) {
        ([], None) => {}
        ([(name, _)], None) => {
            if !name.starts_with('$') {
                lowerer.bindings.insert(name.clone(), raw_state);
            }
        }
        (many, Some(_)) => {
            for (field_idx, (name, ty)) in many.iter().enumerate() {
                let field_reg = lowerer.push(
                    *ty,
                    Operation::RecordField {
                        value: raw_state,
                        field: field_idx,
                    },
                )?;
                if !name.starts_with('$') {
                    lowerer.bindings.insert(name.clone(), field_reg);
                }
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

fn lower_dynamic_handlers(
    env: &SupervisorEnv<'_>,
    tables: &mut SupervisorTables,
    handlers: &mut Vec<Handler>,
) -> Result<Option<DynamicChildSpec>, String> {
    // 3. Dynamic child handlers (`start_child`, `stop_child`, `child_count`).
    let Some(dyn_schema) = &env.schema().dynamic else {
        return Ok(None);
    };
    let target_actor_idx = env
        .external_actors
        .iter()
        .position(|ext| ext.name == dyn_schema.actor)
        .ok_or_else(|| {
            format!(
                "supervisor dynamic child references unknown actor '{}'",
                dyn_schema.actor
            )
        })?;
    let ext_init = &env.external_actors[target_actor_idx].init_parameters;
    let params = ext_init.to_vec();
    handlers.push(env.lower_simple_request(
        tables,
        "start_child".into(),
        params,
        ValueType::Pid,
        |lowerer| {
            let arg_regs = ext_init
                .iter()
                .enumerate()
                .map(|(idx, (_, pty))| lowerer.push(*pty, Operation::Argument(idx)))
                .collect::<Result<Vec<_>, _>>()?;
            lowerer.push(
                ValueType::Pid,
                Operation::SuperviseStartDynamic {
                    actor: target_actor_idx,
                    arguments: arg_regs,
                },
            )
        },
    )?);
    handlers.push(env.lower_simple_request(
        tables,
        "stop_child".into(),
        vec![("child".into(), ValueType::Pid)],
        ValueType::Bool,
        |lowerer| {
            let child_reg = lowerer.push(ValueType::Pid, Operation::Argument(0))?;
            lowerer.push(
                ValueType::Bool,
                Operation::SuperviseStopDynamic { child: child_reg },
            )
        },
    )?);
    handlers.push(env.lower_simple_request(
        tables,
        "child_count".into(),
        Vec::new(),
        ValueType::Int,
        |lowerer| lowerer.push(ValueType::Int, Operation::SuperviseDynamicCount),
    )?);

    Ok(Some(DynamicChildSpec {
        actor: dyn_schema.actor.clone(),
        restart: convert_restart(dyn_schema.restart),
        max_children: dyn_schema.max_children,
    }))
}
