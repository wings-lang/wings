mod calls;
mod function;
mod operands;
mod pure_ops;
mod request_id;
mod supervisor;
use calls::compute_static_call_paths;
pub use operands::operands;

use super::*;

impl Program {
    pub fn validate(&self) -> Result<(), String> {
        for library in &self.native {
            library.validate()?;
        }
        for (name, asynchronous) in &self.capabilities {
            if let Some(alias) = name.strip_prefix("native.")
                && (!asynchronous || !self.native.iter().any(|library| library.name == alias))
            {
                return Err("native capability requires an async binding".into());
            }
        }
        wings_abi::validate_schemas(&self.records, &self.list_schemas, &self.map_schemas)?;
        let bad_type = |ty: ValueType| {
            matches!(ty, ValueType::RecordRef(index) if usize::from(index) >= self.records.len())
                || matches!(ty, ValueType::TypedListRef(index) if usize::from(index) >= self.list_schemas.len())
                || matches!(ty, ValueType::MapRef(index) if usize::from(index) >= self.map_schemas.len())
        };
        if self.functions.iter().any(|procedure| {
            std::iter::once(procedure.result)
                .chain(procedure.parameters.iter().map(|(_, ty)| *ty))
                .any(bad_type)
        }) {
            return Err("invalid named record function signature".into());
        }
        let functions = self
            .functions
            .iter()
            .map(|procedure| &procedure.function)
            .chain(self.handlers.iter().map(|handler| &handler.function))
            .chain(std::iter::once(&self.initializer));
        for function in functions {
            for instruction in &function.instructions {
                if bad_type(instruction.ty) {
                    return Err("invalid named record type index".into());
                }
                match &instruction.operation {
                    Operation::Stdlib { .. } | Operation::JsonKeys(_) => {
                        pure_ops::validate_builtin_layout(self, function, instruction)?
                    }
                    Operation::RecordNew { schema, arguments } => {
                        let record = self
                            .records
                            .get(usize::from(*schema))
                            .ok_or("invalid record schema index")?;
                        if instruction.ty != ValueType::RecordRef(*schema)
                            || record.fields.len() != arguments.len()
                            || record
                                .fields
                                .iter()
                                .zip(arguments)
                                .any(|((_, ty), register)| {
                                    function.instructions.get(*register).map(|value| value.ty)
                                        != Some(*ty)
                                })
                        {
                            return Err("record constructor field type mismatch".into());
                        }
                    }
                    Operation::RecordField { value, field } => {
                        let Some(ValueType::RecordRef(schema)) =
                            function.instructions.get(*value).map(|value| value.ty)
                        else {
                            return Err("record field requires named record".into());
                        };
                        if self
                            .records
                            .get(usize::from(schema))
                            .and_then(|record| record.fields.get(*field))
                            .map(|(_, ty)| *ty)
                            != Some(instruction.ty)
                        {
                            return Err("invalid record field index or result type".into());
                        }
                    }
                    _ => {}
                }
            }
        }
        if bad_type(self.state)
            || self.init_parameters.len() > MAX_PARAMETERS
            || self
                .init_parameters
                .iter()
                .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)) || bad_type(*ty))
            || request_id::init_uses(self)
            || self.handlers.iter().any(|handler| {
                handler
                    .parameters
                    .iter()
                    .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)) || bad_type(*ty))
                    || handler.reply.is_some_and(bad_type)
                    || handler.completion.is_some_and(bad_type)
            })
        {
            return Err("named records cannot be message parameters".into());
        }
        if self.functions.len() > MAX_FUNCTIONS {
            return Err("too many managed functions".into());
        }
        let total = self
            .functions
            .iter()
            .map(|function| &function.function)
            .chain(self.handlers.iter().map(|handler| &handler.function))
            .chain(std::iter::once(&self.initializer))
            .try_fold(0usize, |total, function| {
                total.checked_add(function.instructions.len())
            })
            .ok_or("total IR operation count overflow")?;
        if total > MAX_TOTAL_OPERATIONS {
            return Err("program exceeds 65536 total IR operations".into());
        }
        self.functions
            .iter()
            .map(|function| &function.function)
            .chain(self.handlers.iter().map(|handler| &handler.function))
            .chain(std::iter::once(&self.initializer))
            .flat_map(|function| &function.instructions)
            .try_fold(0usize, |total, instruction| match &instruction.operation {
                Operation::StringLiteral(value) => total.checked_add(value.len()),
                Operation::FormatString { blob, .. } => total.checked_add(blob.len()),
                Operation::BytesLiteral(value) => total.checked_add(value.len()),
                _ => Some(total),
            })
            .filter(|total| *total <= MAX_LITERAL_BYTES)
            .ok_or("program exceeds 1 MiB total string literal bytes")?;
        if self.external_actors.len() > 32 {
            return Err("external actor count exceeds 32".into());
        }
        for ext in &self.external_actors {
            wings_abi::validate_schemas(&ext.records, &ext.list_schemas, &ext.map_schemas)?;
            if ext.init_parameters.len() > MAX_PARAMETERS {
                return Err("external actor init parameters exceed 64".into());
            }
            if ext.handlers.len() > MAX_HANDLERS {
                return Err("external actor exceeds 128 handlers".into());
            }
            if ext
                .handlers
                .iter()
                .any(|handler| handler.parameters.len() > MAX_PARAMETERS)
            {
                return Err("external actor handler exceeds 64 parameters".into());
            }
            if request_id::external_uses(ext) {
                return Err("RequestId is only supported in state or Reply handler id".into());
            }
        }
        let mut call_edges = Vec::with_capacity(self.functions.len());
        let mut own_roots = Vec::with_capacity(self.functions.len());
        for procedure in &self.functions {
            if procedure.parameters.len() > MAX_PARAMETERS {
                return Err("too many managed function parameters".into());
            }
            procedure.function.validate(
                ValueType::Unit,
                &procedure.parameters,
                procedure.result,
                false,
                true,
            )?;
            if procedure
                .function
                .instructions
                .iter()
                .any(|instruction| instruction.operation.is_effect())
            {
                return Err("effects are not supported in managed functions".into());
            }
            call_edges.push(self.validate_call_signatures(&procedure.function)?);
            own_roots.push(procedure.function.root_plan().capacity);
        }
        let acyclic_paths = compute_static_call_paths(&call_edges, &own_roots);
        for (depth, path_roots) in &acyclic_paths {
            if *depth > 32 {
                return Err("function call chain exceeds 32".into());
            }
            if *path_roots > MAX_SHADOW_ROOTS {
                return Err("managed call path exceeds 64 shadow roots".into());
            }
        }
        if request_id::actor_uses(self) {
            return Err("RequestId is only supported in state or Reply handler id".into());
        }
        if self.handlers.len() > MAX_HANDLERS {
            return Err("too many handlers for the scalar prototype".into());
        }
        self.initializer.validate(
            self.state,
            &self.init_parameters,
            ValueType::Unit,
            false,
            false,
        )?;
        self.validate_entry_calls(&self.initializer, &acyclic_paths)?;
        if self
            .initializer
            .instructions
            .iter()
            .any(|instruction| instruction.operation.is_effect())
        {
            return Err("self-send is not supported in initializers".into());
        }
        let context_matches = |handler: &Handler, callback: &Handler, context: &[Register]| {
            callback.context.len() == context.len()
                && context
                    .iter()
                    .zip(&callback.context)
                    .all(|(reg, ty)| handler.function.instructions[*reg].ty == *ty)
        };
        let args_match = |handler: &Handler,
                          arguments: &[Register],
                          params: &[(String, ValueType)],
                          target_records: &[wings_abi::RecordSchema],
                          target_lists: &[ValueType],
                          target_maps: &[wings_abi::MapSchema]| {
            params.len() == arguments.len()
                && arguments.iter().zip(params).all(|(register, (_, ty))| {
                    wings_abi::equivalent_types_with_schemas(
                        &self.records,
                        &self.list_schemas,
                        &self.map_schemas,
                        handler.function.instructions[*register].ty,
                        target_records,
                        target_lists,
                        target_maps,
                        *ty,
                    )
                })
        };
        for handler in &self.handlers {
            if handler.parameters.len() > MAX_PARAMETERS {
                return Err("too many parameters for the scalar prototype".into());
            }
            match handler.kind {
                HandlerKind::Message => {
                    if handler.reply.is_some()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                    {
                        return Err("invalid Message handler metadata".into());
                    }
                }
                HandlerKind::Request => {
                    if handler.reply.is_none()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                    {
                        return Err("invalid Request handler metadata".into());
                    }
                }
                HandlerKind::Down => {
                    if handler.reply.is_some()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                        || handler.parameters.len() != 2
                        || handler.parameters[0].1 != ValueType::Pid
                        || handler.parameters[1].1 != ValueType::Int
                    {
                        return Err("invalid Down handler signature".into());
                    }
                }
                HandlerKind::Reply => {
                    if handler.reply.is_some()
                        || handler
                            .context
                            .iter()
                            .any(|ty| !wings_abi::is_supported_context_type(*ty))
                    {
                        return Err("invalid Reply handler metadata".into());
                    }
                    let ctx_len = handler.context.len();
                    if let Some(ValueType::RecordRef(schema)) = handler.completion {
                        let expansion = wings_abi::expand_record_schema(&self.records, schema)?;
                        if handler.parameters.len() != expansion.count + 2 + ctx_len
                            || handler.parameters[0].1 != ValueType::RequestId
                            || handler.parameters[1].1 != ValueType::Int
                            || handler.parameters[2..2 + expansion.count]
                                .iter()
                                .zip(&expansion.fields[..expansion.count])
                                .any(|((_, actual), expected)| actual != expected)
                            || handler.parameters[2 + expansion.count..]
                                .iter()
                                .zip(&handler.context)
                                .any(|((_, actual), expected)| actual != expected)
                        {
                            return Err("invalid named record completion signature".into());
                        }
                    } else if handler.completion.is_some() {
                        return Err(
                            "explicit completion metadata is reserved for named records".into()
                        );
                    } else if handler.completion_reply().is_none()
                        || handler.parameters[3..]
                            .iter()
                            .zip(&handler.context)
                            .any(|((_, actual), expected)| actual != expected)
                    {
                        return Err("invalid Reply handler signature".into());
                    }
                }
                HandlerKind::Supervisor => {
                    if self.supervisor.is_none()
                        || handler.reply.is_some()
                        || handler.completion.is_some()
                        || !handler.context.is_empty()
                        || handler.source_parameters.is_some()
                    {
                        return Err("invalid Supervisor handler metadata".into());
                    }
                }
            }
            if let Some(ValueType::RecordRef(schema)) = handler.reply {
                wings_abi::expand_record_schema(&self.records, schema)?;
            }
            handler.function.validate(
                self.state,
                &handler.parameters,
                handler.reply.unwrap_or(ValueType::Unit),
                true,
                true,
            )?;
            self.validate_entry_calls(&handler.function, &acyclic_paths)?;
            for instruction in &handler.function.instructions {
                if handler.reply.is_some() && matches!(instruction.operation, Operation::StopSelf) {
                    return Err("self.stop() requires a handler without a reply".into());
                }
                if let Operation::SpawnSelf { arguments } = &instruction.operation
                    && !args_match(
                        handler,
                        arguments,
                        &self.init_parameters,
                        &self.records,
                        &self.list_schemas,
                        &self.map_schemas,
                    )
                {
                    return Err("self-spawn requires matching initializer parameters".into());
                }
                if matches!(
                    instruction.operation,
                    Operation::SuperviseSpawn { .. }
                        | Operation::SuperviseChildPid { .. }
                        | Operation::SuperviseStartDynamic { .. }
                        | Operation::SuperviseStopDynamic { .. }
                        | Operation::SuperviseDynamicCount
                ) {
                    self.validate_supervisor_op(handler, &instruction.operation)?;
                }
                if let Operation::SpawnActor { actor, arguments } = &instruction.operation {
                    let ext = self
                        .external_actors
                        .get(*actor)
                        .ok_or("invalid external actor spawn index")?;
                    if !args_match(
                        handler,
                        arguments,
                        &ext.init_parameters,
                        &ext.records,
                        &ext.list_schemas,
                        &ext.map_schemas,
                    ) {
                        return Err(
                            "external spawn requires matching initializer parameters".into()
                        );
                    }
                }
                if let Operation::SendActor {
                    actor,
                    handler: target,
                    arguments,
                    ..
                }
                | Operation::SendAfterActor {
                    actor,
                    handler: target,
                    arguments,
                    ..
                } = &instruction.operation
                {
                    let ext = self
                        .external_actors
                        .get(*actor)
                        .ok_or("invalid external actor index")?;
                    let target = ext
                        .handlers
                        .get(*target)
                        .ok_or("invalid external send handler")?;
                    if target.kind != HandlerKind::Message
                        || target.reply.is_some()
                        || !args_match(
                            handler,
                            arguments,
                            &target.parameters,
                            &ext.records,
                            &ext.list_schemas,
                            &ext.map_schemas,
                        )
                    {
                        return Err(
                            "external send requires matching one-way handler parameters".into()
                        );
                    }
                }
                if let Operation::Monitor {
                    handler: target, ..
                } = &instruction.operation
                {
                    let target = self
                        .handlers
                        .get(*target)
                        .ok_or("invalid monitor handler")?;
                    if target.kind != HandlerKind::Down
                        || target.reply.is_some()
                        || target.parameters.len() != 2
                        || target.parameters[0].1 != ValueType::Pid
                        || target.parameters[1].1 != ValueType::Int
                    {
                        return Err("monitor requires a Down (Pid, Int) handler".into());
                    }
                }
                if let Operation::RequestActor {
                    actor,
                    handler: target,
                    callback,
                    arguments,
                    context,
                    ..
                } = &instruction.operation
                {
                    let ext = self
                        .external_actors
                        .get(*actor)
                        .ok_or("invalid external actor index")?;
                    let target = ext
                        .handlers
                        .get(*target)
                        .ok_or("invalid external request handler")?;
                    let callback = self
                        .handlers
                        .get(*callback)
                        .ok_or("invalid request completion")?;
                    let compatible_reply = match (callback.completion_reply(), target.reply) {
                        (Some(cb_ty), Some(tgt_ty)) => wings_abi::equivalent_types_with_schemas(
                            &self.records,
                            &self.list_schemas,
                            &self.map_schemas,
                            cb_ty,
                            &ext.records,
                            &ext.list_schemas,
                            &ext.map_schemas,
                            tgt_ty,
                        ),
                        _ => false,
                    };
                    if target.kind != HandlerKind::Request
                        || callback.kind != HandlerKind::Reply
                        || !target.reply.is_some_and(ValueType::is_supported_reply)
                        || !compatible_reply
                        || matches!(target.reply, Some(ValueType::RecordRef(index))
                            if wings_abi::expand_record_schema(&ext.records, index).is_err())
                        || !args_match(
                            handler,
                            arguments,
                            &target.parameters,
                            &ext.records,
                            &ext.list_schemas,
                            &ext.map_schemas,
                        )
                        || !context_matches(handler, callback, context)
                    {
                        return Err(
                            "external request requires a supported reply, matching completion event and matching parameters"
                                .into(),
                        );
                    }
                }
                if let Operation::AsyncHostcall {
                    callback, context, ..
                } = &instruction.operation
                {
                    let callback = self
                        .handlers
                        .get(*callback)
                        .ok_or("invalid async hostcall completion")?;
                    if callback.kind != HandlerKind::Reply
                        || callback.completion_reply() != Some(ValueType::BytesRef)
                        || !context_matches(handler, callback, context)
                    {
                        return Err(
                            "async hostcall requires a bytes completion handler with matching context"
                                .into(),
                        );
                    }
                }
                if let Operation::Request {
                    handler: target,
                    callback,
                    arguments,
                    context,
                    ..
                } = &instruction.operation
                {
                    let target = self
                        .handlers
                        .get(*target)
                        .ok_or("invalid request handler")?;
                    let callback = self
                        .handlers
                        .get(*callback)
                        .ok_or("invalid request completion")?;
                    if target.kind != HandlerKind::Request
                        || callback.kind != HandlerKind::Reply
                        || !target.reply.is_some_and(ValueType::is_supported_reply)
                        || callback.completion_reply() != target.reply
                        || matches!(target.reply, Some(ValueType::RecordRef(index))
                            if wings_abi::expand_record_schema(&self.records, index).is_err())
                        || !args_match(
                            handler,
                            arguments,
                            &target.parameters,
                            &self.records,
                            &self.list_schemas,
                            &self.map_schemas,
                        )
                        || !context_matches(handler, callback, context)
                    {
                        return Err(
                            "request requires a supported reply, matching completion event and matching parameters"
                                .into(),
                        );
                    }
                }
                if let Operation::SendSelf {
                    handler: target,
                    arguments,
                }
                | Operation::SendAfterSelf {
                    handler: target,
                    arguments,
                    ..
                }
                | Operation::Send {
                    handler: target,
                    arguments,
                    ..
                }
                | Operation::SendAfter {
                    handler: target,
                    arguments,
                    ..
                } = &instruction.operation
                {
                    let target = self
                        .handlers
                        .get(*target)
                        .ok_or("invalid self-send handler")?;
                    if target.kind != HandlerKind::Message
                        || target.reply.is_some()
                        || !args_match(
                            handler,
                            arguments,
                            &target.parameters,
                            &self.records,
                            &self.list_schemas,
                            &self.map_schemas,
                        )
                    {
                        return Err("self-send requires matching one-way handler parameters".into());
                    }
                }
            }
        }
        self.validate_supervisor()?;
        Ok(())
    }
}
