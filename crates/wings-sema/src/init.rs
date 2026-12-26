use super::*;

impl Checker {
    pub(super) fn check_actor_init_params(
        &mut self,
        actor: &wings_syntax::ast::Actor,
    ) -> Vec<(String, Type)> {
        let mut init_params = Vec::with_capacity(actor.parameters.len());
        if actor.parameters.len() > 64 {
            self.error(
                "T016",
                "too many parameters: actor constructor exceeds 64 parameters",
                actor.name.span,
            );
        }
        let mut seen_init_names = HashSet::new();
        let mut init_total_nodes = 0usize;
        for param in &actor.parameters {
            if !param.name.text.is_empty() && !is_snake_case(&param.name.text) {
                self.error(
                    "T020",
                    "parameter names must use snake_case",
                    param.name.span,
                );
            }
            if !param.name.text.is_empty()
                && param.name.text != "_"
                && !seen_init_names.insert(param.name.text.clone())
            {
                self.error(
                    "T004",
                    format!("duplicate parameter '{}'", param.name.text),
                    param.name.span,
                );
            }
            let ty = self.resolve_type(&param.ty);
            if ty.contains_request_id() || ty.contains_function() {
                self.error(
                    "T011",
                    format!("{ty} is not supported in actor constructor parameters"),
                    param.ty.span,
                );
            }
            if let Some(nodes) = self.message_nodes(&ty) {
                init_total_nodes += nodes;
                if init_total_nodes > 64 {
                    self.error(
                        "T016",
                        "actor constructor parameter expansion exceeds 64 total nodes",
                        param.ty.span,
                    );
                }
            }
            init_params.push((param.name.text.clone(), ty));
        }
        if !actor.name.text.is_empty() && !self.actor_init_params.contains_key(&actor.name.text) {
            self.actor_init_params
                .insert(actor.name.text.clone(), init_params.clone());
        }
        init_params
    }

    pub(super) fn check_actor_states(
        &mut self,
        actor: &wings_syntax::ast::Actor,
        init_parameters: &[(String, Type)],
    ) -> (HashMap<String, usize>, Vec<(String, Type)>) {
        let mut state_scope = HashMap::new();
        let mut init_scope = HashMap::new();
        for (param, (_, param_ty)) in actor.parameters.iter().zip(init_parameters) {
            if !param.name.text.is_empty() && param.name.text != "_" {
                let sym = self.symbols.len();
                self.symbols.push(Symbol {
                    source: self.source_id(),
                    name: param.name.text.clone(),
                    kind: SymbolKind::Parameter,
                    ty: param_ty.clone(),
                    span: param.name.span,
                    scope: actor.span,
                });
                init_scope.insert(param.name.text.clone(), sym);
            }
        }
        let mut resolved_states = Vec::with_capacity(actor.states.len());
        for state in &actor.states {
            if !state.name.text.is_empty() && !is_snake_case(&state.name.text) {
                self.error("T020", "state names must use snake_case", state.name.span);
            }
            if state.name.text == "_" {
                self.error(
                    "T004",
                    "state bindings cannot use the wildcard '_'",
                    state.name.span,
                );
            }
            self.in_state_initializer = true;
            let actual = self.expression(&state.default, &init_scope);
            self.in_state_initializer = false;
            let actual_has_function = actual.contains_function();
            let declared = match &state.ty {
                Some(ty_expr) => {
                    let decl = self.resolve_type(ty_expr);
                    self.require(&actual, &decl, state.default.span);
                    if let Type::List(ref elem) = decl {
                        self.list_elem_types.insert(
                            (self.source_id(), state.default.span),
                            elem.as_ref().clone(),
                        );
                    }
                    decl
                }
                None => {
                    if matches!(
                        actual,
                        Type::Unknown | Type::Null | Type::EmptyList | Type::EmptyMap | Type::Never
                    ) {
                        self.error(
                            "T002",
                            "cannot infer state type; add an explicit ': type' annotation (e.g. ': pid<Actor>')",
                            state.name.span,
                        );
                        Type::Unknown
                    } else {
                        actual
                    }
                }
            };
            if matches!(
                declared,
                Type::RequestId | Type::Timer | Type::Monitor | Type::ReplyTo(_)
            ) {
                self.error(
                    "T018",
                    format!(
                        "bare '{declared}' cannot be stored in actor state; use '{declared}?' initialized to 'null'"
                    ),
                    state.ty.as_ref().map_or(state.default.span, |ty| ty.span),
                );
            }
            if declared.contains_function() || actual_has_function {
                self.error(
                    "T018",
                    "function values cannot be stored in actor state",
                    state.ty.as_ref().map_or(state.default.span, |ty| ty.span),
                );
            }
            let before_state = self.symbols.len();
            self.bind(
                &state.name,
                SymbolKind::State,
                declared.clone(),
                actor.span,
                &mut state_scope,
            );
            if self.symbols.len() != before_state {
                init_scope.insert(state.name.text.clone(), before_state);
            }
            resolved_states.push((state.name.text.clone(), declared));
        }
        (state_scope, resolved_states)
    }

    pub(super) fn check_spawn_expr(
        &mut self,
        actor_name: &Name,
        arguments: &[Expr],
        expr_span: Span,
        scope: &HashMap<String, usize>,
    ) -> Type {
        if !self.effects_allowed {
            self.error("T018", "'spawn' is only supported in handlers", expr_span);
        }
        let arg_types: Vec<Type> = arguments
            .iter()
            .map(|arg| self.expression(arg, scope))
            .collect();
        if actor_name.text.is_empty() {
            return Type::Unknown;
        }
        let Some(&sym) = self
            .actor_symbols
            .get(&actor_name.text)
            .filter(|_| self.type_name_visible(&actor_name.text))
        else {
            let msg = if self
                .service_symbols
                .get(&actor_name.text)
                .is_some_and(|_| self.type_name_visible(&actor_name.text))
            {
                format!(
                    "cannot spawn service '{}'; spawn a concrete actor that implements it",
                    actor_name.text
                )
            } else {
                format!("unknown actor '{}'", actor_name.text)
            };
            self.error("T002", msg, actor_name.span);
            return Type::Unknown;
        };
        self.references.push(Reference {
            source: self.source_id(),
            span: actor_name.span,
            symbol: sym,
        });
        if let Some(params) = self.actor_init_params.get(&actor_name.text).cloned() {
            if arguments.len() != params.len() {
                self.error(
                    "T013",
                    format!(
                        "actor '{}' expects {} constructor argument(s), found {}",
                        actor_name.text,
                        params.len(),
                        arguments.len()
                    ),
                    expr_span,
                );
            }
            for ((actual, (_, expected)), arg) in arg_types.iter().zip(&params).zip(arguments) {
                if let Type::ServicePid(service_name) = expected {
                    match actual {
                        Type::ServicePid(actual_service) if actual_service == service_name => {}
                        Type::ActorPid(concrete_actor) => {
                            if !self.actor_implements_service(concrete_actor, service_name) {
                                self.error(
                                    "T005",
                                    format!(
                                        "actor '{concrete_actor}' does not implement service '{service_name}'"
                                    ),
                                    arg.span,
                                );
                            } else {
                                self.service_injections.insert(
                                    (self.source_id(), arg.span),
                                    (service_name.clone(), concrete_actor.clone()),
                                );
                            }
                        }
                        Type::Unknown | Type::Never => {}
                        other => {
                            self.error(
                                "T005",
                                format!("expected {expected}, found {other}"),
                                arg.span,
                            );
                        }
                    }
                } else {
                    self.require(actual, expected, arg.span);
                }
                self.check_cross_actor_struct(&actor_name.text, expected, arg.span);
                if let Type::List(ref elem) = *expected {
                    self.list_elem_types
                        .insert((self.source_id(), arg.span), elem.as_ref().clone());
                }
            }
        }
        self.actor_targets.insert(actor_name.text.clone());
        Type::ActorPid(actor_name.text.clone())
    }
}
