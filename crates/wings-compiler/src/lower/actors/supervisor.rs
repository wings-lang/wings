use std::collections::HashMap;

use wings_abi::{
    ChildRestart, DynamicChildSpec, HandlerKind, SupervisorChildSpec, SupervisorSpec,
    SupervisorStrategy, ValueType,
};
use wings_ir::{ExternalActor, Function, Handler, Operation, Procedure, Program};
use wings_sema::Analysis;

use crate::lower::{
    Lowerer, StateLayout,
    context::source_file_table,
    positional_parameter_name,
    schema::{collect_type_tables, sema_type_to_value_type_mut},
};

pub(crate) fn lower_supervisor(
    analysis: &Analysis,
    sup_idx: usize,
    external_actors: &[ExternalActor],
) -> Result<Program, String> {
    let sup = &analysis.parsed.program.supervisors[sup_idx];
    let schema = &analysis.supervisor_schemas[sup_idx];
    let (source_files, source_file_ids) = source_file_table(analysis);
    let (mut records, mut list_schemas, mut map_schemas, enums, mut opt_schemas) =
        collect_type_tables(&schema.structs, &schema.enums, &schema.type_order)?;

    let init_source_params: Vec<(String, ValueType)> = schema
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

    let (state_type, multi_state_schema) = match init_source_params.as_slice() {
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

    let functions: HashMap<&str, (usize, ValueType, Vec<ValueType>)> = analysis
        .parsed
        .program
        .functions
        .iter()
        .zip(&analysis.functions)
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
            source: analysis.sources.functions[index],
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
        lowerer.attach_source(
            analysis,
            analysis.sources.functions[index],
            &source_file_ids,
        );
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
            source_line: None,
        });
    }

    // Initializer saves constructor parameters into supervisor state so every
    // child start/restart handler can re-evaluate child constructor args.
    let init_expanded = init_source_params
        .iter()
        .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
    let mut init_lowerer = Lowerer {
        functions: functions.clone(),
        records: std::mem::take(&mut records),
        list_schemas: std::mem::take(&mut list_schemas),
        map_schemas: std::mem::take(&mut map_schemas),
        opt_schemas: std::mem::take(&mut opt_schemas),
        const_values: Some(&analysis.const_values),
        opaque_types: Some(&analysis.opaque_types),
        enums: Some(&enums),
        ..Lowerer::default()
    };
    init_lowerer.attach_source(
        analysis,
        analysis.sources.supervisors[sup_idx],
        &source_file_ids,
    );
    let mut init_parameters = Vec::new();
    let mut init_nodes = 0usize;
    let mut param_regs = Vec::with_capacity(init_source_params.len());
    for (name, ty) in &init_source_params {
        let reg = init_lowerer.message_parameter(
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
    let initial_state = match (param_regs.as_slice(), multi_state_schema) {
        ([], None) => init_lowerer.push(ValueType::Unit, Operation::Constant(0))?,
        ([single], None) => *single,
        (many, Some(rec_schema)) => init_lowerer.push(
            ValueType::RecordRef(rec_schema),
            Operation::RecordNew {
                schema: rec_schema,
                arguments: many.to_vec(),
            },
        )?,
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

    let mut handlers = Vec::with_capacity(sup.children.len() * 2);
    // 1. Public child PID query handlers (`on <child>() -> pid<Child>?`).
    for (child_idx, child) in sup.children.iter().enumerate() {
        let mut lowerer = Lowerer {
            records: std::mem::take(&mut records),
            list_schemas: std::mem::take(&mut list_schemas),
            map_schemas: std::mem::take(&mut map_schemas),
            opt_schemas: std::mem::take(&mut opt_schemas),
            ..Lowerer::default()
        };
        lowerer.attach_source(
            analysis,
            analysis.sources.supervisors[sup_idx],
            &source_file_ids,
        );
        let raw_state = lowerer.push(state_type, Operation::State)?;
        let pid_reg = lowerer.push(
            ValueType::Pid,
            Operation::SuperviseChildPid { child: child_idx },
        )?;
        records = lowerer.records;
        list_schemas = lowerer.list_schemas;
        map_schemas = lowerer.map_schemas;
        opt_schemas = lowerer.opt_schemas;
        handlers.push(Handler {
            name: child.name.text.clone(),
            public: true,
            source_line: None,
            kind: HandlerKind::Request,
            parameters: Vec::new(),
            source_parameters: None,
            reply: Some(ValueType::Pid),
            completion: None,
            context: Vec::new(),
            function: Function {
                instructions: lowerer.instructions,
                state: raw_state,
                reply: pid_reg,
            },
        });
    }

    // 2. Internal supervisor child-start handlers invoked by the runtime.
    let mut child_specs = Vec::with_capacity(sup.children.len());
    for (child_idx, (child, child_schema)) in sup.children.iter().zip(&schema.children).enumerate()
    {
        let target_actor_idx = external_actors
            .iter()
            .position(|ext| ext.name == child.actor.text)
            .ok_or_else(|| {
                format!(
                    "supervisor child '{}' references unknown actor '{}'",
                    child.name.text, child.actor.text
                )
            })?;
        let mut lowerer = Lowerer {
            source: analysis.sources.supervisors[sup_idx],
            actor_name: sup.name.text.as_str(),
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
            return_reply_ty: Some(ValueType::Unit),
            ..Lowerer::default()
        };
        lowerer.attach_source(
            analysis,
            analysis.sources.supervisors[sup_idx],
            &source_file_ids,
        );
        let raw_state = lowerer.push(state_type, Operation::State)?;
        lowerer.state_layout = StateLayout::Fixed(raw_state);
        match (init_source_params.as_slice(), multi_state_schema) {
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
        let mut arg_regs = Vec::with_capacity(child.arguments.len());
        for arg in &child.arguments {
            arg_regs.push(lowerer.expression(arg)?);
        }
        let mut flattened = lowerer.message_arguments(arg_regs)?;
        let ext_init = &external_actors[target_actor_idx].init_parameters;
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
        records = lowerer.records;
        list_schemas = lowerer.list_schemas;
        map_schemas = lowerer.map_schemas;
        opt_schemas = lowerer.opt_schemas;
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
            restart: match child_schema.restart {
                wings_sema::ChildRestart::Permanent => ChildRestart::Permanent,
                wings_sema::ChildRestart::Transient => ChildRestart::Transient,
                wings_sema::ChildRestart::Temporary => ChildRestart::Temporary,
            },
            start_handler,
        });
    }

    // 3. Dynamic child handlers (`start_child`, `stop_child`, `child_count`).
    let dynamic_spec = if let Some(dyn_schema) = &schema.dynamic {
        let target_actor_idx = external_actors
            .iter()
            .position(|ext| ext.name == dyn_schema.actor)
            .ok_or_else(|| {
                format!(
                    "supervisor dynamic child references unknown actor '{}'",
                    dyn_schema.actor
                )
            })?;
        let ext_init = &external_actors[target_actor_idx].init_parameters;
        // start_child(args...) -> pid<Child>?
        {
            let mut lowerer = Lowerer {
                records: std::mem::take(&mut records),
                list_schemas: std::mem::take(&mut list_schemas),
                map_schemas: std::mem::take(&mut map_schemas),
                opt_schemas: std::mem::take(&mut opt_schemas),
                ..Lowerer::default()
            };
            lowerer.attach_source(
                analysis,
                analysis.sources.supervisors[sup_idx],
                &source_file_ids,
            );
            let raw_state = lowerer.push(state_type, Operation::State)?;
            let mut params = Vec::with_capacity(ext_init.len());
            let mut arg_regs = Vec::with_capacity(ext_init.len());
            for (idx, (pname, pty)) in ext_init.iter().enumerate() {
                params.push((pname.clone(), *pty));
                arg_regs.push(lowerer.push(*pty, Operation::Argument(idx))?);
            }
            let pid_reg = lowerer.push(
                ValueType::Pid,
                Operation::SuperviseStartDynamic {
                    actor: target_actor_idx,
                    arguments: arg_regs,
                },
            )?;
            records = lowerer.records;
            list_schemas = lowerer.list_schemas;
            map_schemas = lowerer.map_schemas;
            opt_schemas = lowerer.opt_schemas;
            handlers.push(Handler {
                name: "start_child".into(),
                public: true,
                source_line: None,
                kind: HandlerKind::Request,
                parameters: params,
                source_parameters: None,
                reply: Some(ValueType::Pid),
                completion: None,
                context: Vec::new(),
                function: Function {
                    instructions: lowerer.instructions,
                    state: raw_state,
                    reply: pid_reg,
                },
            });
        }
        // stop_child(child: pid<Child>) -> bool
        {
            let mut lowerer = Lowerer {
                records: std::mem::take(&mut records),
                list_schemas: std::mem::take(&mut list_schemas),
                map_schemas: std::mem::take(&mut map_schemas),
                opt_schemas: std::mem::take(&mut opt_schemas),
                ..Lowerer::default()
            };
            lowerer.attach_source(
                analysis,
                analysis.sources.supervisors[sup_idx],
                &source_file_ids,
            );
            let raw_state = lowerer.push(state_type, Operation::State)?;
            let child_reg = lowerer.push(ValueType::Pid, Operation::Argument(0))?;
            let stopped = lowerer.push(
                ValueType::Bool,
                Operation::SuperviseStopDynamic { child: child_reg },
            )?;
            records = lowerer.records;
            list_schemas = lowerer.list_schemas;
            map_schemas = lowerer.map_schemas;
            opt_schemas = lowerer.opt_schemas;
            handlers.push(Handler {
                name: "stop_child".into(),
                public: true,
                source_line: None,
                kind: HandlerKind::Request,
                parameters: vec![("child".into(), ValueType::Pid)],
                source_parameters: None,
                reply: Some(ValueType::Bool),
                completion: None,
                context: Vec::new(),
                function: Function {
                    instructions: lowerer.instructions,
                    state: raw_state,
                    reply: stopped,
                },
            });
        }
        // child_count() -> int
        {
            let mut lowerer = Lowerer {
                records: std::mem::take(&mut records),
                list_schemas: std::mem::take(&mut list_schemas),
                map_schemas: std::mem::take(&mut map_schemas),
                opt_schemas: std::mem::take(&mut opt_schemas),
                ..Lowerer::default()
            };
            lowerer.attach_source(
                analysis,
                analysis.sources.supervisors[sup_idx],
                &source_file_ids,
            );
            let raw_state = lowerer.push(state_type, Operation::State)?;
            let count = lowerer.push(ValueType::Int, Operation::SuperviseDynamicCount)?;
            records = lowerer.records;
            list_schemas = lowerer.list_schemas;
            map_schemas = lowerer.map_schemas;
            let _ = lowerer.opt_schemas;
            handlers.push(Handler {
                name: "child_count".into(),
                public: true,
                source_line: None,
                kind: HandlerKind::Request,
                parameters: Vec::new(),
                source_parameters: None,
                reply: Some(ValueType::Int),
                completion: None,
                context: Vec::new(),
                function: Function {
                    instructions: lowerer.instructions,
                    state: raw_state,
                    reply: count,
                },
            });
        }
        Some(DynamicChildSpec {
            actor: dyn_schema.actor.clone(),
            restart: match dyn_schema.restart {
                wings_sema::ChildRestart::Permanent => ChildRestart::Permanent,
                wings_sema::ChildRestart::Transient => ChildRestart::Transient,
                wings_sema::ChildRestart::Temporary => ChildRestart::Temporary,
            },
            max_children: dyn_schema.max_children,
        })
    } else {
        None
    };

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
        records,
        list_schemas,
        map_schemas,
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
