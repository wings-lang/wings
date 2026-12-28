//! Structural and type-safety validation of lowered `wings-ir` actor programs.

mod calls;
mod effects;
mod function;
mod operands;
mod pure_ops;
mod request_id;
mod supervisor;
use calls::compute_static_call_paths;
pub use operands::operands;

use super::*;

impl Program {
    pub fn schema_set(&self) -> wings_abi::SchemaSet<'_> {
        self.schemas.as_ref()
    }

    fn is_bad_type(&self, ty: ValueType) -> bool {
        let schemas = self.schemas.as_ref();
        matches!(ty, ValueType::RecordRef(index) if usize::from(index) >= schemas.records.len())
            || matches!(ty, ValueType::ListRef(index) if usize::from(index) >= schemas.lists.len())
            || matches!(ty, ValueType::MapRef(index) if usize::from(index) >= schemas.maps.len())
    }

    pub(super) fn args_match(
        &self,
        handler: &Handler,
        arguments: &[Register],
        params: &[(String, ValueType)],
        target_schemas: wings_abi::SchemaSet<'_>,
    ) -> bool {
        params.len() == arguments.len()
            && arguments.iter().zip(params).all(|(register, (_, ty))| {
                wings_abi::equivalent_types(
                    self.schema_set(),
                    handler.function.instructions[*register].ty,
                    target_schemas,
                    *ty,
                )
            })
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_capabilities_and_schemas()?;
        self.validate_function_record_ops()?;
        self.validate_program_limits()?;
        self.validate_external_actors()?;
        let acyclic_paths = self.validate_procedures()?;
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
            self.schema_set(),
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
        for handler in &self.handlers {
            self.validate_handler(handler, &acyclic_paths)?;
        }
        self.validate_supervisor()?;
        Ok(())
    }

    fn validate_capabilities_and_schemas(&self) -> Result<(), String> {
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
        wings_abi::validate_schemas(self.schema_set())?;
        if self.functions.iter().any(|procedure| {
            std::iter::once(procedure.result)
                .chain(procedure.parameters.iter().map(|(_, ty)| *ty))
                .any(|ty| self.is_bad_type(ty))
        }) {
            return Err("invalid named record function signature".into());
        }
        Ok(())
    }

    fn validate_function_record_ops(&self) -> Result<(), String> {
        let functions = self
            .functions
            .iter()
            .map(|procedure| &procedure.function)
            .chain(self.handlers.iter().map(|handler| &handler.function))
            .chain(std::iter::once(&self.initializer));
        for function in functions {
            for instruction in &function.instructions {
                if self.is_bad_type(instruction.ty) {
                    return Err("invalid named record type index".into());
                }
                match &instruction.operation {
                    Operation::Stdlib { .. } | Operation::JsonKeys(_) => {
                        pure_ops::validate_builtin_layout(self, function, instruction)?
                    }
                    Operation::RecordNew { schema, arguments } => {
                        let record = self
                            .schemas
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
                            .schemas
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
        Ok(())
    }

    fn validate_program_limits(&self) -> Result<(), String> {
        if self.is_bad_type(self.state)
            || self.init_parameters.len() > MAX_PARAMETERS
            || self
                .init_parameters
                .iter()
                .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)) || self.is_bad_type(*ty))
            || request_id::init_uses(self)
            || self.handlers.iter().any(|handler| {
                handler
                    .parameters
                    .iter()
                    .any(|(_, ty)| matches!(ty, ValueType::RecordRef(_)) || self.is_bad_type(*ty))
                    || handler.reply.is_some_and(|ty| self.is_bad_type(ty))
                    || handler.completion.is_some_and(|ty| self.is_bad_type(ty))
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
        Ok(())
    }

    fn validate_external_actors(&self) -> Result<(), String> {
        if self.external_actors.len() > 32 {
            return Err("external actor count exceeds 32".into());
        }
        for ext in &self.external_actors {
            wings_abi::validate_schemas(ext.schema_set())?;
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
        Ok(())
    }

    fn validate_procedures(&self) -> Result<Vec<(usize, usize)>, String> {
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
                self.schema_set(),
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
        Ok(acyclic_paths)
    }

    fn validate_handler(
        &self,
        handler: &Handler,
        acyclic_paths: &[(usize, usize)],
    ) -> Result<(), String> {
        if handler.parameters.len() > MAX_PARAMETERS {
            return Err("too many parameters for the scalar prototype".into());
        }
        self.validate_handler_metadata(handler)?;
        if let Some(ValueType::RecordRef(schema)) = handler.reply {
            wings_abi::expand_record_schema(&self.schemas.records, schema)?;
        }
        handler.function.validate(
            self.state,
            &handler.parameters,
            handler.reply.unwrap_or(ValueType::Unit),
            self.schema_set(),
            true,
            true,
        )?;
        self.validate_entry_calls(&handler.function, acyclic_paths)?;
        for instruction in &handler.function.instructions {
            self.validate_handler_effect(handler, &instruction.operation)?;
        }
        Ok(())
    }

    fn validate_handler_metadata(&self, handler: &Handler) -> Result<(), String> {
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
                    let expansion = wings_abi::expand_record_schema(&self.schemas.records, schema)?;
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
                    return Err("explicit completion metadata is reserved for named records".into());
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
        Ok(())
    }
}
