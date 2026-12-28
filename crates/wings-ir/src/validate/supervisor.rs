use wings_abi::HandlerKind;

use super::{Operation, Program};

impl Program {
    pub(super) fn validate_supervisor(&self) -> Result<(), String> {
        let Some(spec) = &self.supervisor else {
            return Ok(());
        };
        wings_abi::validate_supervisor_spec(spec)?;
        let mut seen = std::collections::HashSet::new();
        for child in &spec.children {
            if !seen.insert(child.start_handler) {
                return Err("duplicate supervisor start_handler index".into());
            }
            let Some(start) = self.handlers.get(usize::from(child.start_handler)) else {
                return Err("supervisor child start_handler index is out of range".into());
            };
            if start.kind != HandlerKind::Supervisor
                || start.reply.is_some()
                || start.completion.is_some()
                || !start.context.is_empty()
                || !start.parameters.is_empty()
            {
                return Err("invalid supervisor child start handler signature".into());
            }
        }
        Ok(())
    }

    pub(super) fn validate_supervisor_op(
        &self,
        handler: &super::Handler,
        op: &Operation,
    ) -> Result<(), String> {
        match op {
            Operation::SuperviseSpawn {
                child,
                actor,
                arguments,
            } => {
                let Some(spec) = &self.supervisor else {
                    return Err("SuperviseSpawn requires a supervisor program".into());
                };
                if handler.kind != HandlerKind::Supervisor || *child >= spec.children.len() {
                    return Err("invalid SuperviseSpawn handler or child index".into());
                }
                let ext = self
                    .external_actors
                    .get(*actor)
                    .ok_or("invalid external actor index in SuperviseSpawn")?;
                if ext.name != spec.children[*child].actor {
                    return Err("SuperviseSpawn actor does not match child spec".into());
                }
                if ext.init_parameters.len() != arguments.len()
                    || arguments
                        .iter()
                        .zip(&ext.init_parameters)
                        .any(|(register, (_, ty))| {
                            !wings_abi::equivalent_types_with_schemas(
                                wings_abi::SchemaSet {
                                    records: &self.records,
                                    lists: &self.list_schemas,
                                    maps: &self.map_schemas,
                                },
                                handler.function.instructions[*register].ty,
                                wings_abi::SchemaSet {
                                    records: &ext.records,
                                    lists: &ext.list_schemas,
                                    maps: &ext.map_schemas,
                                },
                                *ty,
                            )
                        })
                {
                    return Err(
                        "SuperviseSpawn requires matching child initializer parameters".into(),
                    );
                }
            }
            Operation::SuperviseChildPid { child } => {
                let Some(spec) = &self.supervisor else {
                    return Err("SuperviseChildPid requires a supervisor program".into());
                };
                if *child >= spec.children.len() {
                    return Err("SuperviseChildPid child index out of range".into());
                }
            }
            Operation::SuperviseStartDynamic { actor, arguments } => {
                let Some(spec) = &self.supervisor else {
                    return Err("SuperviseStartDynamic requires a supervisor program".into());
                };
                let Some(dyn_spec) = &spec.dynamic else {
                    return Err("SuperviseStartDynamic requires a dynamic child spec".into());
                };
                let ext = self
                    .external_actors
                    .get(*actor)
                    .ok_or("invalid external actor index in SuperviseStartDynamic")?;
                if ext.name != dyn_spec.actor {
                    return Err("SuperviseStartDynamic actor does not match dynamic spec".into());
                }
                if ext.init_parameters.len() != arguments.len()
                    || arguments
                        .iter()
                        .zip(&ext.init_parameters)
                        .any(|(register, (_, ty))| {
                            !wings_abi::equivalent_types_with_schemas(
                                wings_abi::SchemaSet {
                                    records: &self.records,
                                    lists: &self.list_schemas,
                                    maps: &self.map_schemas,
                                },
                                handler.function.instructions[*register].ty,
                                wings_abi::SchemaSet {
                                    records: &ext.records,
                                    lists: &ext.list_schemas,
                                    maps: &ext.map_schemas,
                                },
                                *ty,
                            )
                        })
                {
                    return Err(
                        "SuperviseStartDynamic requires matching child initializer parameters"
                            .into(),
                    );
                }
            }
            Operation::SuperviseStopDynamic { .. } | Operation::SuperviseDynamicCount => {
                let Some(spec) = &self.supervisor else {
                    return Err("dynamic supervisor op requires a supervisor program".into());
                };
                if spec.dynamic.is_none() {
                    return Err("dynamic supervisor op requires a dynamic child spec".into());
                }
            }
            _ => {}
        }
        Ok(())
    }
}
