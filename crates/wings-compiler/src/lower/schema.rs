use super::*;

#[derive(Clone, Debug)]
pub(super) struct EnumVariantLayout {
    pub(super) name: String,
    pub(super) tag: i64,
    pub(super) fields: Vec<(Option<String>, usize, ValueType)>,
}

#[derive(Clone, Debug)]
pub(super) struct EnumLayout {
    pub(super) schema: u16,
    pub(super) repr: Option<wings_syntax::ast::ByteIntWidth>,
    pub(super) variants: Vec<EnumVariantLayout>,
}

pub(super) fn value_type_key(ty: ValueType) -> String {
    match ty {
        ValueType::Int => "int".into(),
        ValueType::Float => "float".into(),
        ValueType::Bool => "bool".into(),
        ValueType::Unit => "unit".into(),
        ValueType::ListRef => "list".into(),
        ValueType::TypedListRef(idx) => format!("tlist{idx}"),
        ValueType::BytesRef => "bytes".into(),
        ValueType::StringRef => "str".into(),
        ValueType::Pid => "pid".into(),
        ValueType::RequestId => "req".into(),
        ValueType::RecordRef(idx) => format!("rec{idx}"),
        ValueType::MapRef => "map".into(),
        ValueType::JsonRef => "json".into(),
    }
}

pub(super) fn ensure_list_schema(
    elem: ValueType,
    list_schemas: &mut Vec<ValueType>,
) -> Result<ValueType, String> {
    if elem == ValueType::Int {
        return Ok(ValueType::ListRef);
    }
    if let Some(pos) = list_schemas.iter().position(|&ty| ty == elem) {
        return Ok(ValueType::TypedListRef(pos as u16));
    }
    if list_schemas.len() >= wings_abi::MAX_LIST_SCHEMAS {
        return Err(format!(
            "list schema count exceeds {}",
            wings_abi::MAX_LIST_SCHEMAS
        ));
    }
    let idx = u16::try_from(list_schemas.len()).map_err(|_| "list schema index overflow")?;
    list_schemas.push(elem);
    Ok(ValueType::TypedListRef(idx))
}

pub(super) fn ensure_exit_reason_record(
    records: &mut Vec<wings_abi::RecordSchema>,
) -> Result<u16, String> {
    if let Some(pos) = records.iter().position(|r| r.name == "ExitReason") {
        return Ok(pos as u16);
    }
    let schema = u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
    records.push(wings_abi::RecordSchema {
        name: "ExitReason".into(),
        fields: vec![
            ("$tag".to_owned(), ValueType::Int),
            ("$p0".to_owned(), ValueType::StringRef),
        ],
    });
    Ok(schema)
}

pub(super) fn ensure_reply_record(
    inner: ValueType,
    records: &mut Vec<wings_abi::RecordSchema>,
) -> Result<u16, String> {
    let exit_schema = ensure_exit_reason_record(records)?;
    let name = format!("$Reply${}", value_type_key(inner));
    if let Some(pos) = records.iter().position(|r| r.name == name) {
        return Ok(pos as u16);
    }
    let schema = u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
    records.push(wings_abi::RecordSchema {
        name,
        fields: vec![
            ("$tag".to_owned(), ValueType::Int),
            ("$p0".to_owned(), inner),
            ("$p1".to_owned(), ValueType::RecordRef(exit_schema)),
        ],
    });
    Ok(schema)
}

pub(super) fn abi_handler_kind(kind: wings_sema::HandlerKind) -> wings_abi::HandlerKind {
    match kind {
        wings_sema::HandlerKind::Message => wings_abi::HandlerKind::Message,
        wings_sema::HandlerKind::Request => wings_abi::HandlerKind::Request,
        wings_sema::HandlerKind::Reply => wings_abi::HandlerKind::Reply,
        wings_sema::HandlerKind::Down => wings_abi::HandlerKind::Down,
    }
}

pub(super) fn ensure_opt_record(
    inner: ValueType,
    records: &mut Vec<wings_abi::RecordSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<ValueType, String> {
    if inner == ValueType::Pid || inner == ValueType::RequestId {
        return Ok(inner);
    }
    if let Some(&(_, schema)) = opt_schemas.iter().find(|(t, _)| *t == inner) {
        return Ok(ValueType::RecordRef(schema));
    }
    let schema = u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
    records.push(wings_abi::RecordSchema {
        name: format!("$Opt${}", value_type_key(inner)),
        fields: vec![
            ("$present".to_owned(), ValueType::Bool),
            ("$value".to_owned(), inner),
        ],
    });
    opt_schemas.push((inner, schema));
    Ok(ValueType::RecordRef(schema))
}

pub(super) type CollectedActorTypes = (
    Vec<wings_abi::RecordSchema>,
    Vec<ValueType>,
    HashMap<String, EnumLayout>,
    Vec<(ValueType, u16)>,
);

pub(super) fn collect_actor_types(
    tables: &wings_sema::ActorTables,
) -> Result<CollectedActorTypes, String> {
    collect_type_tables(&tables.structs, &tables.enums, &tables.type_order)
}

pub(super) fn collect_type_tables(
    struct_decls: &[wings_sema::StructSchema],
    enum_decls: &[wings_sema::EnumSchema],
    type_order: &[wings_sema::TypeDeclKind],
) -> Result<CollectedActorTypes, String> {
    let mut records = Vec::new();
    let mut list_schemas = Vec::new();
    let mut enums = HashMap::new();
    let mut opt_schemas = Vec::new();
    for kind in type_order {
        match *kind {
            wings_sema::TypeDeclKind::Struct(idx) => {
                let decl = &struct_decls[idx];
                let fields = decl
                    .fields
                    .iter()
                    .map(|(name, ty)| {
                        Ok((
                            name.clone(),
                            sema_type_to_value_type_mut(
                                ty,
                                &mut records,
                                &mut list_schemas,
                                &mut opt_schemas,
                            )?,
                        ))
                    })
                    .collect::<Result<Vec<_>, String>>()?;
                records.push(wings_abi::RecordSchema {
                    name: decl.name.clone(),
                    fields,
                });
            }
            wings_sema::TypeDeclKind::Enum(idx) => {
                let decl = &enum_decls[idx];
                let mut record_fields = vec![("$tag".to_owned(), ValueType::Int)];
                let mut payload_slots: Vec<ValueType> = Vec::new();
                let mut variants = Vec::with_capacity(decl.variants.len());
                for (v_idx, variant) in decl.variants.iter().enumerate() {
                    let mut used = vec![false; payload_slots.len()];
                    let source_fields: Vec<(Option<String>, &Type)> = match &variant.fields {
                        wings_sema::EnumVariantFieldsSchema::Unit => Vec::new(),
                        wings_sema::EnumVariantFieldsSchema::Tuple(types) => {
                            types.iter().map(|t| (None, t)).collect()
                        }
                        wings_sema::EnumVariantFieldsSchema::Named(fields) => {
                            fields.iter().map(|(n, t)| (Some(n.clone()), t)).collect()
                        }
                    };
                    let mut mapped_fields = Vec::with_capacity(source_fields.len());
                    for (opt_name, ty) in source_fields {
                        let vty = sema_type_to_value_type_mut(
                            ty,
                            &mut records,
                            &mut list_schemas,
                            &mut opt_schemas,
                        )?;
                        let slot = if let Some(pos) = payload_slots
                            .iter()
                            .enumerate()
                            .find_map(|(i, &st)| (st == vty && !used[i]).then_some(i))
                        {
                            used[pos] = true;
                            1 + pos
                        } else {
                            let pos = payload_slots.len();
                            payload_slots.push(vty);
                            used.push(true);
                            record_fields.push((format!("$p{pos}"), vty));
                            1 + pos
                        };
                        mapped_fields.push((opt_name, slot, vty));
                    }
                    variants.push(EnumVariantLayout {
                        name: variant.name.clone(),
                        tag: variant.value.unwrap_or(v_idx as i64),
                        fields: mapped_fields,
                    });
                }
                let schema =
                    u16::try_from(records.len()).map_err(|_| "record schema index overflow")?;
                records.push(wings_abi::RecordSchema {
                    name: decl.name.clone(),
                    fields: record_fields,
                });
                enums.insert(
                    decl.name.clone(),
                    EnumLayout {
                        schema,
                        repr: decl.repr,
                        variants,
                    },
                );
            }
        }
    }
    Ok((records, list_schemas, enums, opt_schemas))
}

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

pub(super) fn build_external_actors(analysis: &Analysis) -> Result<Vec<ExternalActor>, String> {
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
        let (mut records, mut list_schemas, _, mut opt_schemas) = collect_actor_types(tables)?;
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
        let (mut records, mut list_schemas, _, mut opt_schemas) =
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
        let handlers = sup
            .children
            .iter()
            .map(|child| ExternalHandler {
                name: child.name.text.clone(),
                kind: wings_abi::HandlerKind::Request,
                parameters: Vec::new(),
                reply: Some(ValueType::Pid),
            })
            .collect();
        out.push(ExternalActor {
            name: sup.name.text.clone(),
            records,
            list_schemas,
            init_parameters,
            handlers,
        });
    }
    Ok(out)
}

pub(super) fn tuple_schema(
    types: &[ValueType],
    records: &mut Vec<wings_abi::RecordSchema>,
) -> Result<u16, String> {
    let name = format!(
        "$Tuple${}",
        types
            .iter()
            .copied()
            .map(value_type_key)
            .collect::<Vec<_>>()
            .join("$")
    );
    if let Some(index) = records.iter().position(|record| record.name == name) {
        return Ok(index as u16);
    }
    let schema = u16::try_from(records.len()).map_err(|_| "too many tuple schemas")?;
    let fields = types
        .iter()
        .enumerate()
        .map(|(index, ty)| (format!("${}_{index}", types.len()), *ty))
        .collect();
    records.push(wings_abi::RecordSchema { name, fields });
    Ok(schema)
}

pub(super) fn sema_type_to_value_type_mut(
    ty: &Type,
    records: &mut Vec<wings_abi::RecordSchema>,
    list_schemas: &mut Vec<ValueType>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<ValueType, String> {
    match ty {
        Type::Int | Type::Duration | Type::Size | Type::Opaque(_, wings_sema::OpaqueRepr::Int) => {
            Ok(ValueType::Int)
        }
        Type::Float => Ok(ValueType::Float),
        Type::Bool => Ok(ValueType::Bool),
        Type::Unit => Ok(ValueType::Unit),
        Type::Tuple(items) => {
            let types = items
                .iter()
                .map(|item| sema_type_to_value_type_mut(item, records, list_schemas, opt_schemas))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(ValueType::RecordRef(tuple_schema(&types, records)?))
        }
        Type::EmptyList => Ok(ValueType::ListRef),
        Type::EmptyMap | Type::Map(_, _) => Ok(ValueType::MapRef),
        Type::List(inner) => {
            if matches!(inner.as_ref(), Type::Int | Type::Unknown) {
                Ok(ValueType::ListRef)
            } else {
                let elem_vty =
                    sema_type_to_value_type_mut(inner, records, list_schemas, opt_schemas)?;
                ensure_list_schema(elem_vty, list_schemas)
            }
        }
        Type::Bytes => Ok(ValueType::BytesRef),
        Type::String | Type::Opaque(_, wings_sema::OpaqueRepr::String) => Ok(ValueType::StringRef),
        Type::Json => Ok(ValueType::JsonRef),
        Type::Pid | Type::ActorPid(_) | Type::Null => Ok(ValueType::Pid),
        Type::RequestId => Ok(ValueType::RequestId),
        Type::ExitReason => Ok(ValueType::RecordRef(ensure_exit_reason_record(records)?)),
        Type::Reply(inner) => {
            let inner_vty = sema_type_to_value_type_mut(inner, records, list_schemas, opt_schemas)?;
            Ok(ValueType::RecordRef(ensure_reply_record(
                inner_vty, records,
            )?))
        }
        Type::Optional(inner) => {
            if matches!(inner.as_ref(), Type::Pid | Type::ActorPid(_)) {
                Ok(ValueType::Pid)
            } else if matches!(inner.as_ref(), Type::RequestId) {
                Ok(ValueType::RequestId)
            } else {
                let inner_vty =
                    sema_type_to_value_type_mut(inner, records, list_schemas, opt_schemas)?;
                ensure_opt_record(inner_vty, records, opt_schemas)
            }
        }
        Type::Struct(name) | Type::Enum(name) => records
            .iter()
            .position(|r| &r.name == name)
            .map(|idx| ValueType::RecordRef(idx as u16))
            .ok_or_else(|| format!("unknown struct schema '{name}'")),
        _ => Err(format!("unsupported value type {ty}")),
    }
}
