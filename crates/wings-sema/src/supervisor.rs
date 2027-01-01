mod dynamic;

use std::collections::{HashMap, HashSet};

use wings_syntax::ast::{ExprKind, Supervisor};

use crate::{
    Checker, ChildRestart, HandlerKind, Reference, SupervisorChildSchema, SupervisorSchema,
    SupervisorStrategy, Symbol, SymbolKind, Type, is_snake_case,
};

const MAX_SUPERVISOR_PARAMS: usize = 8;
const MAX_SUPERVISOR_CHILDREN: usize = 8;
const MAX_SUPERVISOR_RESTARTS: i64 = 64;
const MAX_SUPERVISOR_WITHIN_MS: i64 = 86_400_000;
const MAX_SUPERVISOR_DEPTH: usize = 8;

impl Checker {
    pub(super) fn check_supervisor_init_params(&mut self, sup: &Supervisor) -> Vec<(String, Type)> {
        let mut init_params = Vec::with_capacity(sup.parameters.len());
        if sup.parameters.len() > MAX_SUPERVISOR_PARAMS {
            self.error(
                "T016",
                format!("too many parameters: supervisor constructor exceeds {MAX_SUPERVISOR_PARAMS} parameters"),
                sup.name.span,
            );
        }
        let mut seen = HashSet::new();
        let mut total_nodes = 0usize;
        for param in &sup.parameters {
            if !param.name.text.is_empty() && !is_snake_case(&param.name.text) {
                self.error(
                    "T020",
                    "parameter names must use snake_case",
                    param.name.span,
                );
            }
            if !param.name.text.is_empty()
                && param.name.text != "_"
                && !seen.insert(param.name.text.clone())
            {
                self.error(
                    "T004",
                    format!("duplicate parameter '{}'", param.name.text),
                    param.name.span,
                );
            }
            let ty = self.resolve_type(&param.ty);
            if ty.contains_request_id()
                || ty.contains_function()
                || self.type_contains_service_pid(&ty)
            {
                self.error(
                    "T011",
                    format!("{ty} is not supported in supervisor constructor parameters"),
                    param.ty.span,
                );
            }
            if let Some(nodes) = self.message_nodes(&ty) {
                total_nodes += nodes;
                if total_nodes > 64 {
                    self.error(
                        "T016",
                        "supervisor constructor parameter expansion exceeds 64 total nodes",
                        param.ty.span,
                    );
                }
            }
            init_params.push((param.name.text.clone(), ty));
        }
        if !sup.name.text.is_empty() && !self.actor_init_params.contains_key(&sup.name.text) {
            self.actor_init_params
                .insert(sup.name.text.clone(), init_params.clone());
        }
        init_params
    }

    pub(super) fn precheck_supervisor(
        &mut self,
        sup: &Supervisor,
        init_parameters: Vec<(String, Type)>,
        structs: Vec<crate::StructSchema>,
        enums: Vec<crate::EnumSchema>,
        type_order: Vec<crate::TypeDeclKind>,
    ) -> SupervisorSchema {
        let strategy = match &sup.strategy {
            Some(name) if name.text == "one_for_one" => SupervisorStrategy::OneForOne,
            Some(name) if name.text == "one_for_all" => SupervisorStrategy::OneForAll,
            Some(name) if name.text == "rest_for_one" => SupervisorStrategy::RestForOne,
            Some(name) => {
                self.error(
                    "T022",
                    format!(
                        "unknown supervisor strategy '{}'; expected 'one_for_one', 'one_for_all' or 'rest_for_one'",
                        name.text
                    ),
                    name.span,
                );
                SupervisorStrategy::OneForOne
            }
            None => {
                self.error(
                    "T022",
                    "supervisor requires a 'strategy' ('one_for_one', 'one_for_all' or 'rest_for_one')",
                    sup.name.span,
                );
                SupervisorStrategy::OneForOne
            }
        };

        let eval_sup_int = |checker: &mut Checker, expr: &wings_syntax::ast::Expr| -> Option<i64> {
            match &expr.kind {
                ExprKind::Integer(value) => Some(*value),
                ExprKind::Name(name) => {
                    if let Some(&sym) = checker
                        .const_symbols
                        .get(&name.text)
                        .filter(|_| checker.type_name_visible(&name.text))
                    {
                        checker.references.push(Reference {
                            source: checker.source_id(),
                            span: name.span,
                            symbol: sym,
                        });
                        if let Some(crate::ConstValue::Int(v)) =
                            checker.const_values.get(&name.text)
                        {
                            return Some(*v);
                        }
                    }
                    None
                }
                _ => None,
            }
        };

        let max_restarts = match &sup.max_restarts {
            Some((_, expr)) => match eval_sup_int(self, expr) {
                Some(value) if (0..=MAX_SUPERVISOR_RESTARTS).contains(&value) => value as u32,
                _ => {
                    self.error(
                        "T022",
                        format!(
                            "supervisor 'max_restarts' must be an integer literal in 0..={MAX_SUPERVISOR_RESTARTS}"
                        ),
                        expr.span,
                    );
                    0
                }
            },
            None => {
                self.error("T022", "supervisor requires 'max_restarts'", sup.name.span);
                0
            }
        };

        let eval_sup_duration =
            |checker: &mut Checker, expr: &wings_syntax::ast::Expr| -> Option<i64> {
                match &expr.kind {
                    ExprKind::Duration(value) => Some(*value),
                    ExprKind::Name(name) => {
                        if let Some(&sym) = checker
                            .const_symbols
                            .get(&name.text)
                            .filter(|_| checker.type_name_visible(&name.text))
                        {
                            checker.references.push(Reference {
                                source: checker.source_id(),
                                span: name.span,
                                symbol: sym,
                            });
                            if let Some(crate::ConstValue::Duration(v)) =
                                checker.const_values.get(&name.text)
                            {
                                return Some(*v);
                            }
                        }
                        None
                    }
                    _ => None,
                }
            };

        let within_ms = match &sup.within {
            Some((_, expr)) => match eval_sup_duration(self, expr) {
                Some(value) if (1..=MAX_SUPERVISOR_WITHIN_MS).contains(&value) => value as u64,
                _ => {
                    self.error(
                        "T022",
                        format!(
                            "supervisor 'within' must be a positive duration literal in 1ms..={MAX_SUPERVISOR_WITHIN_MS}ms"
                        ),
                        expr.span,
                    );
                    1
                }
            },
            None => {
                self.error("T022", "supervisor requires 'within'", sup.name.span);
                1
            }
        };

        if sup.children.is_empty() && sup.dynamic.is_none() {
            self.error(
                "T022",
                "supervisor must declare at least one child or a 'dynamic' child spec",
                sup.name.span,
            );
        } else if sup.children.len() > MAX_SUPERVISOR_CHILDREN {
            self.error(
                "T022",
                format!("supervisor cannot exceed {MAX_SUPERVISOR_CHILDREN} children"),
                sup.name.span,
            );
        }

        let mut child_names = HashMap::new();
        let mut handler_map = HashMap::new();
        let mut children = Vec::with_capacity(sup.children.len());

        for child in &sup.children {
            if !child.name.text.is_empty() && !is_snake_case(&child.name.text) {
                self.error(
                    "T020",
                    "supervisor child names must use snake_case",
                    child.name.span,
                );
            }
            if child.name.text == "_" {
                self.error(
                    "T004",
                    "supervisor child name cannot be '_'",
                    child.name.span,
                );
            }
            let restart = match &child.restart {
                None => ChildRestart::Permanent,
                Some(name) if name.text == "permanent" => ChildRestart::Permanent,
                Some(name) if name.text == "transient" => ChildRestart::Transient,
                Some(name) if name.text == "temporary" => ChildRestart::Temporary,
                Some(name) => {
                    self.error(
                        "T022",
                        format!(
                            "unknown child restart policy '{}'; expected 'permanent', 'transient' or 'temporary'",
                            name.text
                        ),
                        name.span,
                    );
                    ChildRestart::Permanent
                }
            };
            let target_ok = if child.actor.text.is_empty() {
                false
            } else if let Some(&sym) = self
                .actor_symbols
                .get(&child.actor.text)
                .filter(|_| self.type_name_visible(&child.actor.text))
            {
                self.references.push(Reference {
                    source: self.source_id(),
                    span: child.actor.span,
                    symbol: sym,
                });
                true
            } else {
                self.error(
                    "T002",
                    format!("unknown actor '{}'", child.actor.text),
                    child.actor.span,
                );
                false
            };
            let reply_ty = if target_ok {
                Type::Optional(Box::new(Type::ActorPid(child.actor.text.clone())))
            } else {
                Type::Unknown
            };
            let before = self.symbols.len();
            self.bind(
                &child.name,
                SymbolKind::Handler,
                Type::Message {
                    parameters: Vec::new(),
                    reply: Some(Box::new(reply_ty)),
                    kind: HandlerKind::Request,
                    is_pub: true,
                },
                sup.span,
                &mut child_names,
            );
            if self.symbols.len() != before {
                handler_map.insert(child.name.text.clone(), before);
            }
            children.push(SupervisorChildSchema {
                name: child.name.text.clone(),
                actor: child.actor.text.clone(),
                restart,
            });
        }

        let dynamic = sup.dynamic.as_ref().map(|dyn_child| {
            self.check_dynamic_child(dyn_child, sup.span, &mut child_names, &mut handler_map)
        });

        if !sup.name.text.is_empty() && !self.actor_handlers.contains_key(&sup.name.text) {
            self.actor_handlers
                .insert(sup.name.text.clone(), handler_map);
        }

        SupervisorSchema {
            strategy,
            max_restarts,
            within_ms,
            init_parameters,
            structs,
            enums,
            type_order,
            children,
            dynamic,
        }
    }

    pub(super) fn check_supervisor_children_args(
        &mut self,
        sup: &Supervisor,
        init_parameters: &[(String, Type)],
    ) {
        let mut init_scope = HashMap::new();
        for (param, (_, param_ty)) in sup.parameters.iter().zip(init_parameters) {
            if !param.name.text.is_empty() && param.name.text != "_" {
                let sym = self.symbols.len();
                self.symbols.push(Symbol {
                    source: self.source_id(),
                    name: param.name.text.clone(),
                    kind: SymbolKind::Parameter,
                    ty: param_ty.clone(),
                    span: param.name.span,
                    scope: sup.span,
                });
                init_scope.insert(param.name.text.clone(), sym);
            }
        }
        for child in &sup.children {
            self.in_supervisor_child_arg = true;
            let arg_types: Vec<Type> = child
                .arguments
                .iter()
                .map(|arg| self.expression(arg, &init_scope))
                .collect();
            self.in_supervisor_child_arg = false;
            if let Some(params) = self.actor_init_params.get(&child.actor.text).cloned() {
                if child.arguments.len() != params.len() {
                    self.error(
                        "T013",
                        format!(
                            "actor '{}' expects {} constructor argument(s), found {}",
                            child.actor.text,
                            params.len(),
                            child.arguments.len()
                        ),
                        child.span,
                    );
                }
                for ((actual, (_, expected)), arg) in
                    arg_types.iter().zip(&params).zip(&child.arguments)
                {
                    self.require(actual, expected, arg.span);
                    self.check_cross_actor_struct(&child.actor.text, expected, arg.span);
                    if let Type::List(ref elem) = *expected {
                        self.list_elem_types
                            .insert((self.source_id(), arg.span), elem.as_ref().clone());
                    }
                }
            }
        }
    }

    pub(super) fn check_all_supervisors(
        &mut self,
        program: &wings_syntax::ast::Program,
        local_supervisor_count: usize,
        global_structs: &crate::StructMap,
        global_enums: &crate::EnumMap,
        top_order: &[crate::TypeDeclKind],
    ) -> Vec<SupervisorSchema> {
        let top_struct_schemas: Vec<crate::StructSchema> = program
            .structs
            .iter()
            .map(|decl| crate::StructSchema {
                name: decl.name.text.clone(),
                fields: global_structs
                    .get(&decl.name.text)
                    .map(|(_, fields)| fields.clone())
                    .unwrap_or_default(),
            })
            .collect();
        let top_enum_schemas: Vec<crate::EnumSchema> = program
            .enums
            .iter()
            .map(|decl| {
                let entry = global_enums.get(&decl.name.text);
                crate::EnumSchema {
                    name: decl.name.text.clone(),
                    repr: entry.and_then(|e| e.repr),
                    variants: entry.map(|e| e.variants.clone()).unwrap_or_default(),
                }
            })
            .collect();
        let mut schemas = Vec::with_capacity(program.supervisors.len());
        for (sup_index, sup) in program.supervisors.iter().enumerate() {
            self.set_supervisor_source(sup_index);
            self.set_type_context(sup_index < local_supervisor_count);
            let diag_checkpoint = self.diagnostics.len();
            self.current_actor = sup.name.text.clone();
            self.structs = global_structs.clone();
            self.enums = global_enums.clone();
            let init_params = self.check_supervisor_init_params(sup);
            let schema = self.precheck_supervisor(
                sup,
                init_params,
                top_struct_schemas.clone(),
                top_enum_schemas.clone(),
                top_order.to_vec(),
            );
            if !sup.name.text.is_empty() {
                self.actor_structs
                    .insert(sup.name.text.clone(), global_structs.clone());
                self.actor_enums
                    .insert(sup.name.text.clone(), global_enums.clone());
            }
            if sup_index >= local_supervisor_count {
                self.diagnostics.truncate(diag_checkpoint);
            }
            schemas.push(schema);
        }
        schemas
    }

    pub(super) fn check_supervisor_bodies(
        &mut self,
        supervisors: &[Supervisor],
        supervisor_schemas: &[SupervisorSchema],
        local_supervisor_count: usize,
        top_fn_map: &HashMap<String, (usize, usize)>,
        global_structs: &crate::StructMap,
        global_enums: &crate::EnumMap,
    ) {
        for (sup_index, sup) in supervisors.iter().enumerate() {
            if sup_index >= local_supervisor_count {
                continue;
            }
            self.set_supervisor_source(sup_index);
            self.set_type_context(true);
            self.current_actor = sup.name.text.clone();
            self.functions = top_fn_map.clone();
            self.current_call_targets.clear();
            self.handlers = HashMap::new();
            self.effects_allowed = false;
            self.structs = global_structs.clone();
            self.enums = global_enums.clone();
            let init_params = supervisor_schemas[sup_index].init_parameters.clone();
            self.check_supervisor_children_args(sup, &init_params);
        }
        self.check_supervision_cycles(supervisors, local_supervisor_count);
    }

    pub(super) fn check_supervision_cycles(
        &mut self,
        supervisors: &[Supervisor],
        local_supervisor_count: usize,
    ) {
        let by_name: HashMap<&str, &Supervisor> = supervisors
            .iter()
            .filter(|sup| !sup.name.text.is_empty())
            .map(|sup| (sup.name.text.as_str(), sup))
            .collect();
        for (index, sup) in supervisors.iter().enumerate() {
            if index >= local_supervisor_count || sup.name.text.is_empty() {
                continue;
            }
            self.set_supervisor_source(index);
            let mut visiting = HashSet::new();
            visiting.insert(sup.name.text.as_str());
            for child in &sup.children {
                if let Some(msg) =
                    check_child_cycle(child.actor.text.as_str(), &by_name, &mut visiting, 1)
                {
                    self.error("T022", msg, child.actor.span);
                }
            }
            if let Some(dyn_child) = &sup.dynamic
                && let Some(msg) =
                    check_child_cycle(dyn_child.actor.text.as_str(), &by_name, &mut visiting, 1)
            {
                self.error("T022", msg, dyn_child.actor.span);
            }
        }
    }
}

fn check_child_cycle<'a>(
    name: &'a str,
    by_name: &HashMap<&'a str, &'a Supervisor>,
    visiting: &mut HashSet<&'a str>,
    depth: usize,
) -> Option<String> {
    if depth > MAX_SUPERVISOR_DEPTH {
        return Some(format!(
            "supervisor nesting depth exceeds {MAX_SUPERVISOR_DEPTH}"
        ));
    }
    if !visiting.insert(name) {
        return Some(format!("cyclic supervision tree involving '{name}'"));
    }
    if let Some(sup) = by_name.get(name) {
        for child in &sup.children {
            if let Some(err) =
                check_child_cycle(child.actor.text.as_str(), by_name, visiting, depth + 1)
            {
                visiting.remove(name);
                return Some(err);
            }
        }
        if let Some(dyn_child) = &sup.dynamic
            && let Some(err) =
                check_child_cycle(dyn_child.actor.text.as_str(), by_name, visiting, depth + 1)
        {
            visiting.remove(name);
            return Some(err);
        }
    }
    visiting.remove(name);
    None
}
