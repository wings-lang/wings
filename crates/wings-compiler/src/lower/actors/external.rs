use crate::lower::schema::{
    abi_handler_kind, collect_actor_types, collect_type_tables, sema_type_to_value_type_mut,
};
use crate::lower::*;

fn expand_external_param(
    ty: ValueType,
    name: &str,
    expanded: bool,
    records: &[wings_abi::RecordSchema],
    parameters: &mut Vec<(String, ValueType)>,
    nodes: &mut usize,
) -> Result<(), String> {
    *nodes += 1;
    if *nodes > 64 {
        return Err("message struct expansion exceeds 64 total nodes".into());
    }
    if let ValueType::RecordRef(schema) = ty {
        let fields = records[usize::from(schema)].fields.clone();
        for (field, field_ty) in fields {
            expand_external_param(field_ty, &field, expanded, records, parameters, nodes)?;
        }
    } else {
        let index = parameters.len();
        parameters.push((
            if expanded {
                format!("field_{index}")
            } else {
                name.into()
            },
            ty,
        ));
    }
    Ok(())
}

pub(crate) fn build_external_actors(analysis: &Analysis) -> Result<Vec<ExternalActor>, String> {
    let mut out = Vec::with_capacity(
        analysis.parsed.program.actors.len() + analysis.parsed.program.supervisors.len(),
    );
    for (actor, tables) in analysis
        .parsed
        .program
        .actors
        .iter()
        .zip(&analysis.actor_tables)
    {
        let (mut records, mut list_schemas, mut map_schemas, _, mut opt_schemas) =
            collect_actor_types(tables)?;
        let init_source_params: Vec<(String, ValueType)> = tables
            .init_parameters
            .iter()
            .enumerate()
            .map(|(idx, (name, ty))| {
                Ok((
                    positional_parameter_name(name, idx),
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
        let init_expanded = init_source_params
            .iter()
            .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
        let mut init_parameters = Vec::new();
        let mut init_nodes = 0usize;
        for (name, ty) in &init_source_params {
            expand_external_param(
                *ty,
                name,
                init_expanded,
                &records,
                &mut init_parameters,
                &mut init_nodes,
            )?;
        }
        let mut handlers = Vec::with_capacity(tables.handlers.len());
        for (handler, signature) in actor.handlers.iter().zip(&tables.handlers) {
            let source_params: Vec<(String, ValueType)> = match signature.kind {
                wings_sema::HandlerKind::Reply if signature.parameters.len() >= 2 => {
                    let last = signature.parameters.len() - 1;
                    if let Type::Reply(inner) = &signature.parameters[last].1 {
                        let inner_vty = sema_type_to_value_type_mut(
                            inner,
                            &mut records,
                            &mut list_schemas,
                            &mut map_schemas,
                            &mut opt_schemas,
                        )?;
                        let mut params = vec![
                            (signature.parameters[0].0.clone(), ValueType::RequestId),
                            ("$status".to_owned(), ValueType::Int),
                            (signature.parameters[last].0.clone(), inner_vty),
                        ];
                        for (name, ty) in &signature.parameters[1..last] {
                            params.push((
                                name.clone(),
                                sema_type_to_value_type_mut(
                                    ty,
                                    &mut records,
                                    &mut list_schemas,
                                    &mut map_schemas,
                                    &mut opt_schemas,
                                )?,
                            ));
                        }
                        params
                    } else {
                        return Err("on reply handler requires Reply<T> final parameter".into());
                    }
                }
                wings_sema::HandlerKind::Down if signature.parameters.len() == 2 => vec![
                    (signature.parameters[0].0.clone(), ValueType::Pid),
                    ("$reason_code".to_owned(), ValueType::Int),
                ],
                _ => signature
                    .parameters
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
                    .collect::<Result<_, String>>()?,
            };
            let expanded = source_params
                .iter()
                .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
            let is_record_completion = signature.kind == wings_sema::HandlerKind::Reply
                && source_params.len() >= 3
                && source_params[0].1 == ValueType::RequestId
                && source_params[1].1 == ValueType::Int
                && matches!(source_params[2].1, ValueType::RecordRef(_));
            let mut parameters = Vec::new();
            let mut nodes = 0usize;
            for (idx, (name, ty)) in source_params.iter().enumerate() {
                if is_record_completion && (idx == 2 || idx == 3) {
                    nodes = 0;
                }
                expand_external_param(*ty, name, expanded, &records, &mut parameters, &mut nodes)?;
            }
            let reply = signature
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
            handlers.push(ExternalHandler {
                name: handler.name.text.clone(),
                kind: abi_handler_kind(signature.kind),
                parameters,
                reply,
            });
        }
        out.push(ExternalActor {
            name: actor.name.text.clone(),
            records,
            list_schemas,
            map_schemas,
            init_parameters,
            handlers,
        });
    }
    for (sup, schema) in analysis
        .parsed
        .program
        .supervisors
        .iter()
        .zip(&analysis.supervisor_schemas)
    {
        let (mut records, mut list_schemas, mut map_schemas, _, mut opt_schemas) =
            collect_type_tables(&schema.structs, &schema.enums, &schema.type_order)?;
        let init_source_params: Vec<(String, ValueType)> = schema
            .init_parameters
            .iter()
            .enumerate()
            .map(|(idx, (name, ty))| {
                Ok((
                    positional_parameter_name(name, idx),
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
        let init_expanded = init_source_params
            .iter()
            .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
        let mut init_parameters = Vec::new();
        let mut init_nodes = 0usize;
        for (name, ty) in &init_source_params {
            expand_external_param(
                *ty,
                name,
                init_expanded,
                &records,
                &mut init_parameters,
                &mut init_nodes,
            )?;
        }
        let mut handlers: Vec<ExternalHandler> = sup
            .children
            .iter()
            .map(|child| ExternalHandler {
                name: child.name.text.clone(),
                kind: wings_abi::HandlerKind::Request,
                parameters: Vec::new(),
                reply: Some(ValueType::Pid),
            })
            .collect();
        if let Some(dyn_schema) = &schema.dynamic {
            let child_init_params = analysis
                .parsed
                .program
                .actors
                .iter()
                .zip(&analysis.actor_tables)
                .find(|(a, _)| a.name.text == dyn_schema.actor)
                .map(|(_, t)| t.init_parameters.clone())
                .or_else(|| {
                    analysis
                        .parsed
                        .program
                        .supervisors
                        .iter()
                        .zip(&analysis.supervisor_schemas)
                        .find(|(s, _)| s.name.text == dyn_schema.actor)
                        .map(|(_, s)| s.init_parameters.clone())
                })
                .unwrap_or_default();
            let mut start_params = Vec::new();
            let start_source: Vec<(String, ValueType)> = child_init_params
                .iter()
                .enumerate()
                .map(|(idx, (name, ty))| {
                    Ok((
                        positional_parameter_name(name, idx),
                        schema::sema_type_to_value_type_mut(
                            ty,
                            &mut records,
                            &mut list_schemas,
                            &mut map_schemas,
                            &mut opt_schemas,
                        )?,
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let start_expanded = start_source
                .iter()
                .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)));
            let mut start_nodes = 0usize;
            for (name, ty) in &start_source {
                expand_external_param(
                    *ty,
                    name,
                    start_expanded,
                    &records,
                    &mut start_params,
                    &mut start_nodes,
                )?;
            }
            handlers.push(ExternalHandler {
                name: "start_child".into(),
                kind: wings_abi::HandlerKind::Request,
                parameters: start_params,
                reply: Some(ValueType::Pid),
            });
            handlers.push(ExternalHandler {
                name: "stop_child".into(),
                kind: wings_abi::HandlerKind::Request,
                parameters: vec![("child".into(), ValueType::Pid)],
                reply: Some(ValueType::Bool),
            });
            handlers.push(ExternalHandler {
                name: "child_count".into(),
                kind: wings_abi::HandlerKind::Request,
                parameters: Vec::new(),
                reply: Some(ValueType::Int),
            });
        }
        out.push(ExternalActor {
            name: sup.name.text.clone(),
            records,
            list_schemas,
            map_schemas,
            init_parameters,
            handlers,
        });
    }
    Ok(out)
}
