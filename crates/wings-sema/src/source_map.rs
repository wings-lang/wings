use wings_source::SourceId;
use wings_syntax::ast::Program;

use super::{Checker, TypeDeclKind};

#[derive(Clone, Debug, Default)]
pub struct ProgramSources {
    pub(crate) order: std::collections::HashMap<SourceId, usize>,
    pub consts: Vec<SourceId>,
    pub type_aliases: Vec<SourceId>,
    pub structs: Vec<SourceId>,
    pub enums: Vec<SourceId>,
    pub services: Vec<SourceId>,
    pub functions: Vec<SourceId>,
    pub actors: Vec<SourceId>,
    pub supervisors: Vec<SourceId>,
    pub actor_functions: Vec<Vec<SourceId>>,
}

impl ProgramSources {
    pub fn local(program: &Program, source: SourceId) -> Self {
        Self {
            order: Default::default(),
            consts: vec![source; program.consts.len()],
            type_aliases: vec![source; program.type_aliases.len()],
            structs: vec![source; program.structs.len()],
            enums: vec![source; program.enums.len()],
            services: vec![source; program.services.len()],
            functions: vec![source; program.functions.len()],
            actors: vec![source; program.actors.len()],
            supervisors: vec![source; program.supervisors.len()],
            actor_functions: program
                .actors
                .iter()
                .map(|actor| vec![source; actor.functions.len()])
                .collect(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct SourceContext {
    pub program: ProgramSources,
    pub fallback: SourceId,
}

impl Checker {
    pub(super) fn swap_types(&mut self, types: &mut super::model::InstanceTypes) {
        use std::mem::swap;
        swap(
            &mut self.optional_expr_types,
            &mut types.optional_expr_types,
        );
        swap(&mut self.list_elem_types, &mut types.list_elem_types);
        swap(&mut self.map_types, &mut types.map_types);
        swap(&mut self.reply_inner_types, &mut types.reply_inner_types);
        swap(&mut self.reply_expr_types, &mut types.reply_expr_types);
    }

    pub(super) fn source_id(&self) -> SourceId {
        self.current_source.unwrap_or(SourceId(0))
    }

    pub(super) fn set_service_source(&mut self, index: usize) {
        self.current_source = self
            .source_map
            .as_ref()
            .and_then(|sources| sources.services.get(index).copied());
    }

    pub(super) fn set_actor_source(&mut self, index: usize) {
        self.current_source = self
            .source_map
            .as_ref()
            .and_then(|sources| sources.actors.get(index).copied());
    }

    pub(super) fn set_supervisor_source(&mut self, index: usize) {
        self.current_source = self
            .source_map
            .as_ref()
            .and_then(|sources| sources.supervisors.get(index).copied());
    }

    pub(super) fn set_const_source(&mut self, index: usize) {
        self.current_source = self
            .source_map
            .as_ref()
            .and_then(|sources| sources.consts.get(index).copied());
    }

    pub(super) fn set_type_alias_source(&mut self, index: usize) {
        self.current_source = self
            .source_map
            .as_ref()
            .and_then(|sources| sources.type_aliases.get(index).copied());
    }

    pub(super) fn set_top_type_source(&mut self, kind: TypeDeclKind) {
        self.current_source = self.source_map.as_ref().and_then(|sources| match kind {
            TypeDeclKind::Struct(index) => sources.structs.get(index).copied(),
            TypeDeclKind::Enum(index) => sources.enums.get(index).copied(),
        });
    }

    pub(super) fn set_function_source(&mut self, actor: Option<usize>, index: usize) {
        self.current_source = self.source_map.as_ref().and_then(|sources| {
            if let Some(actor) = actor {
                sources
                    .actor_functions
                    .get(actor)
                    .and_then(|functions| functions.get(index).copied())
            } else {
                sources.functions.get(index).copied()
            }
        });
    }
}
