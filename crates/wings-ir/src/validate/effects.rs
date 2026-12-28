//! Effect-operation validation for lowered IR handlers.

use super::*;

impl Program {
    pub(super) fn validate_handler_effect(
        &self,
        handler: &Handler,
        operation: &Operation,
    ) -> Result<(), String> {
        let context_matches = |callback: &Handler, context: &[Register]| {
            callback.context.len() == context.len()
                && context
                    .iter()
                    .zip(&callback.context)
                    .all(|(reg, ty)| handler.function.instructions[*reg].ty == *ty)
        };
        match operation {
            Operation::StopSelf if handler.reply.is_some() => {
                Err("self.stop() requires a handler without a reply".into())
            }
            Operation::SpawnSelf { arguments } => {
                if !self.args_match(handler, arguments, &self.init_parameters, self.schema_set()) {
                    return Err("self-spawn requires matching initializer parameters".into());
                }
                Ok(())
            }
            Operation::SuperviseSpawn { .. }
            | Operation::SuperviseChildPid { .. }
            | Operation::SuperviseStartDynamic { .. }
            | Operation::SuperviseStopDynamic { .. }
            | Operation::SuperviseDynamicCount => self.validate_supervisor_op(handler, operation),
            Operation::SpawnActor { actor, arguments } => {
                let ext = self
                    .external_actors
                    .get(*actor)
                    .ok_or("invalid external actor spawn index")?;
                let ext_schemas =
                    wings_abi::SchemaSet::new(&ext.records, &ext.list_schemas, &ext.map_schemas);
                if !self.args_match(handler, arguments, &ext.init_parameters, ext_schemas) {
                    return Err("external spawn requires matching initializer parameters".into());
                }
                Ok(())
            }
            Operation::SendActor {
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
            } => {
                let ext = self
                    .external_actors
                    .get(*actor)
                    .ok_or("invalid external actor index")?;
                let target = ext
                    .handlers
                    .get(*target)
                    .ok_or("invalid external send handler")?;
                let ext_schemas =
                    wings_abi::SchemaSet::new(&ext.records, &ext.list_schemas, &ext.map_schemas);
                if target.kind != HandlerKind::Message
                    || target.reply.is_some()
                    || !self.args_match(handler, arguments, &target.parameters, ext_schemas)
                {
                    return Err("external send requires matching one-way handler parameters".into());
                }
                Ok(())
            }
            Operation::Monitor {
                handler: target, ..
            } => {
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
                Ok(())
            }
            Operation::RequestActor {
                actor,
                handler: target,
                callback,
                arguments,
                context,
                ..
            } => {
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
                let ext_schemas =
                    wings_abi::SchemaSet::new(&ext.records, &ext.list_schemas, &ext.map_schemas);
                let compatible_reply = match (callback.completion_reply(), target.reply) {
                    (Some(cb_ty), Some(tgt_ty)) => wings_abi::equivalent_types_with_schemas(
                        self.schema_set(),
                        cb_ty,
                        ext_schemas,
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
                    || !self.args_match(handler, arguments, &target.parameters, ext_schemas)
                    || !context_matches(callback, context)
                {
                    return Err(
                        "external request requires a supported reply, matching completion event and matching parameters"
                            .into(),
                    );
                }
                Ok(())
            }
            Operation::AsyncHostcall {
                callback, context, ..
            } => {
                let callback = self
                    .handlers
                    .get(*callback)
                    .ok_or("invalid async hostcall completion")?;
                if callback.kind != HandlerKind::Reply
                    || callback.completion_reply() != Some(ValueType::BytesRef)
                    || !context_matches(callback, context)
                {
                    return Err(
                        "async hostcall requires a bytes completion handler with matching context"
                            .into(),
                    );
                }
                Ok(())
            }
            Operation::Request {
                handler: target,
                callback,
                arguments,
                context,
                ..
            } => {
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
                    || !self.args_match(handler, arguments, &target.parameters, self.schema_set())
                    || !context_matches(callback, context)
                {
                    return Err(
                        "request requires a supported reply, matching completion event and matching parameters"
                            .into(),
                    );
                }
                Ok(())
            }
            Operation::SendSelf {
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
            } => {
                let target = self
                    .handlers
                    .get(*target)
                    .ok_or("invalid self-send handler")?;
                if target.kind != HandlerKind::Message
                    || target.reply.is_some()
                    || !self.args_match(handler, arguments, &target.parameters, self.schema_set())
                {
                    return Err("self-send requires matching one-way handler parameters".into());
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
