use super::*;

impl Checker {
    pub(crate) fn host_requirement(&mut self, capability: &Expr, asynchronous: bool) {
        if let ExprKind::String(name) = &capability.kind {
            if crate::project::valid_capability(name) {
                self.capabilities
                    .entry((name.clone(), asynchronous))
                    .or_insert(capability.span);
                return;
            }
        }
        self.error("T019", "host capability must be a literal name (1..128 ASCII letters, digits, '.', '-' or '_')", capability.span);
    }

    pub(super) fn check_effect_expr(
        &mut self,
        expression: &Expr,
        scope: &HashMap<String, usize>,
    ) -> Type {
        match &expression.kind {
            ExprKind::Send {
                target,
                message,
                arguments,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "message send ('.tell(...)') is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                let resolved_target = match &target_ty {
                    Type::Pid => {
                        // Bare `pid` carries no actor evidence: resolving the
                        // handler against the current actor would silently
                        // deliver the message with the wrong handler table.
                        self.error(
                            "T018",
                            "cannot send to a bare 'pid'; annotate the target as 'pid<Actor>'",
                            target.span,
                        );
                        None
                    }
                    Type::ActorPid(name) => Some(name.clone()),
                    Type::Unknown => None,
                    other => {
                        self.error("T005", format!("expected pid, found {other}"), target.span);
                        None
                    }
                };
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if let Some(target_actor) = resolved_target {
                    self.actor_targets.insert(target_actor.clone());
                    self.target_actors
                        .insert((self.source_id(), expression.span), target_actor.clone());
                    let msg_sym = if target_actor == self.current_actor {
                        self.handlers.get(&message.text).copied()
                    } else {
                        self.actor_handlers
                            .get(&target_actor)
                            .and_then(|m| m.get(&message.text))
                            .copied()
                    };
                    if let Some(sym) = msg_sym {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: message.span,
                            symbol: sym,
                        });
                        if let Type::Message {
                            parameters, kind, ..
                        } = self.symbols[sym].ty.clone()
                        {
                            match kind {
                                HandlerKind::Reply => {
                                    self.error(
                                        "T018",
                                        "'on reply' completion handlers cannot be sent directly",
                                        message.span,
                                    );
                                }
                                HandlerKind::Down => {
                                    self.error(
                                        "T018",
                                        "'on down' monitor handlers cannot be sent directly",
                                        message.span,
                                    );
                                }
                                HandlerKind::Request => {
                                    self.error(
                                        "T018",
                                        "'.tell(...)' requires a one-way handler; use '.ask(...)' for request/reply handlers",
                                        message.span,
                                    );
                                }
                                HandlerKind::Message => {}
                            }
                            if arguments.len() != parameters.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "message '{}' expects {} argument(s), found {}",
                                        message.text,
                                        parameters.len(),
                                        arguments.len()
                                    ),
                                    expression.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                arg_types.iter().zip(&parameters).zip(arguments)
                            {
                                self.require(actual, expected, arg.span);
                                self.check_cross_actor_struct(&target_actor, expected, arg.span);
                            }
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown message handler '{}'", message.text),
                            message.span,
                        );
                    }
                }
                Type::Unit
            }
            ExprKind::SendAfter {
                target,
                delay,
                message,
                arguments,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'send_after(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                let resolved_target = match &target_ty {
                    Type::Pid => {
                        self.error(
                            "T018",
                            "cannot schedule a message to a bare 'pid'; annotate the target as 'pid<Actor>'",
                            target.span,
                        );
                        None
                    }
                    Type::ActorPid(name) => Some(name.clone()),
                    Type::Unknown => None,
                    other => {
                        self.error("T005", format!("expected pid, found {other}"), target.span);
                        None
                    }
                };
                let delay_ty = self.expression(delay, scope);
                self.require(&delay_ty, &Type::Int, delay.span);
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if let Some(target_actor) = resolved_target {
                    self.actor_targets.insert(target_actor.clone());
                    self.target_actors
                        .insert((self.source_id(), expression.span), target_actor.clone());
                    let msg_sym = if target_actor == self.current_actor {
                        self.handlers.get(&message.text).copied()
                    } else {
                        self.actor_handlers
                            .get(&target_actor)
                            .and_then(|m| m.get(&message.text))
                            .copied()
                    };
                    if let Some(sym) = msg_sym {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: message.span,
                            symbol: sym,
                        });
                        if let Type::Message {
                            parameters, kind, ..
                        } = self.symbols[sym].ty.clone()
                        {
                            match kind {
                                HandlerKind::Reply => {
                                    self.error(
                                        "T018",
                                        "'on reply' completion handlers cannot be scheduled with send_after",
                                        message.span,
                                    );
                                }
                                HandlerKind::Down => {
                                    self.error(
                                        "T018",
                                        "'on down' monitor handlers cannot be scheduled with send_after",
                                        message.span,
                                    );
                                }
                                HandlerKind::Request => {
                                    self.error(
                                        "T018",
                                        "'send_after' requires a one-way handler",
                                        message.span,
                                    );
                                }
                                HandlerKind::Message => {}
                            }
                            if arguments.len() != parameters.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "message '{}' expects {} argument(s), found {}",
                                        message.text,
                                        parameters.len(),
                                        arguments.len()
                                    ),
                                    expression.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                arg_types.iter().zip(&parameters).zip(arguments)
                            {
                                self.require(actual, expected, arg.span);
                                self.check_cross_actor_struct(&target_actor, expected, arg.span);
                            }
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown message handler '{}'", message.text),
                            message.span,
                        );
                    }
                }
                Type::Unit
            }
            ExprKind::Monitor { target, handler } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'monitor(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                if !matches!(target_ty, Type::Pid | Type::ActorPid(_) | Type::Unknown) {
                    self.error(
                        "T005",
                        format!("expected pid, found {target_ty}"),
                        target.span,
                    );
                }
                if let Some(&sym) = self.handlers.get(&handler.text) {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: handler.span,
                        symbol: sym,
                    });
                    if let Type::Message {
                        parameters, kind, ..
                    } = self.symbols[sym].ty.clone()
                    {
                        if kind != HandlerKind::Down || parameters.len() != 2 {
                            self.error(
                                "T018",
                                "monitor handler must be declared with 'on down <name>(dead: pid, reason: ExitReason)'",
                                handler.span,
                            );
                        } else {
                            if !matches!(target_ty, Type::Unknown) {
                                self.require(&target_ty, &parameters[0].1, handler.span);
                            }
                            self.require(&parameters[1].1, &Type::ExitReason, handler.span);
                        }
                    }
                } else if !handler.text.is_empty() {
                    self.error(
                        "T018",
                        format!("unknown monitor handler '{}'", handler.text),
                        handler.span,
                    );
                }
                Type::Unit
            }
            ExprKind::Ask {
                target,
                message,
                arguments,
                timeout,
                then,
                then_args,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'.ask(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let target_ty = self.expression(target, scope);
                let resolved_target = match &target_ty {
                    Type::Pid => {
                        self.error(
                            "T018",
                            "cannot send a request to a bare 'pid'; annotate the target as 'pid<Actor>'",
                            target.span,
                        );
                        None
                    }
                    Type::ActorPid(name) => Some(name.clone()),
                    Type::Unknown => None,
                    other => {
                        self.error("T005", format!("expected pid, found {other}"), target.span);
                        None
                    }
                };
                let timeout_ty = self.expression(timeout, scope);
                self.require(&timeout_ty, &Type::Int, timeout.span);
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                let then_arg_types: Vec<Type> = then_args
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();

                let mut target_reply: Option<Type> = None;
                if let Some(target_actor) = resolved_target {
                    self.actor_targets.insert(target_actor.clone());
                    self.target_actors
                        .insert((self.source_id(), expression.span), target_actor.clone());
                    let msg_sym = if target_actor == self.current_actor {
                        self.handlers.get(&message.text).copied()
                    } else {
                        self.actor_handlers
                            .get(&target_actor)
                            .and_then(|m| m.get(&message.text))
                            .copied()
                    };
                    if let Some(msg_sym) = msg_sym {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: message.span,
                            symbol: msg_sym,
                        });
                        if let Type::Message {
                            parameters,
                            reply,
                            kind,
                        } = self.symbols[msg_sym].ty.clone()
                        {
                            if kind != HandlerKind::Request || reply.is_none() {
                                self.error(
                                    "T018",
                                    "'.ask(...)' requires a handler that returns '-> type'",
                                    message.span,
                                );
                            } else {
                                if let Some(ref rep_ty) = reply {
                                    self.check_cross_actor_struct(
                                        &target_actor,
                                        rep_ty,
                                        message.span,
                                    );
                                }
                                target_reply = reply.map(|b| *b);
                            }
                            if arguments.len() != parameters.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "message '{}' expects {} argument(s), found {}",
                                        message.text,
                                        parameters.len(),
                                        arguments.len()
                                    ),
                                    expression.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                arg_types.iter().zip(&parameters).zip(arguments)
                            {
                                self.require(actual, expected, arg.span);
                                self.check_cross_actor_struct(&target_actor, expected, arg.span);
                            }
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown request message '{}'", message.text),
                            message.span,
                        );
                    }
                }

                if let Some(&then_sym) = self.handlers.get(&then.text) {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: then.span,
                        symbol: then_sym,
                    });
                    if let Type::Message {
                        parameters, kind, ..
                    } = self.symbols[then_sym].ty.clone()
                    {
                        if kind != HandlerKind::Reply || parameters.len() < 2 {
                            self.error(
                                "T018",
                                "'then:' handler must be declared with 'on reply'",
                                then.span,
                            );
                        } else {
                            let expected_ctx = &parameters[1..parameters.len() - 1];
                            if then_args.len() != expected_ctx.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "completion handler '{}' expects {} context argument(s), found {}",
                                        then.text,
                                        expected_ctx.len(),
                                        then_args.len()
                                    ),
                                    then.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                then_arg_types.iter().zip(expected_ctx).zip(then_args)
                            {
                                self.require(actual, expected, arg.span);
                            }
                            if let Some(expected_reply) = &target_reply {
                                let reply_param = &parameters[parameters.len() - 1].1;
                                if then.text.starts_with("$then") {
                                    if let Type::Message { parameters, .. } =
                                        &mut self.symbols[then_sym].ty
                                    {
                                        parameters[1].1 =
                                            Type::Reply(Box::new(expected_reply.clone()));
                                    }
                                } else if let Type::Reply(reply_inner) = reply_param {
                                    self.require(expected_reply, reply_inner, then.span);
                                } else {
                                    self.require(
                                        &Type::Reply(Box::new(expected_reply.clone())),
                                        reply_param,
                                        then.span,
                                    );
                                }
                            }
                        }
                    }
                } else if !then.text.is_empty() {
                    self.error(
                        "T018",
                        format!("unknown completion handler '{}'", then.text),
                        then.span,
                    );
                }
                Type::RequestId
            }
            ExprKind::HostcallAsync {
                native,
                capability,
                payload,
                timeout,
                then,
                then_args,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'hostcall_async(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let capability_ty = self.expression(capability, scope);
                self.require(&capability_ty, &Type::String, capability.span);
                self.host_requirement(capability, true);
                if *native {
                    self.check_native_call(payload, scope);
                } else {
                    if matches!(&capability.kind, ExprKind::String(name) if name.starts_with("native."))
                    {
                        self.error(
                            "T019",
                            "native capabilities require native_async",
                            capability.span,
                        );
                    }
                    let payload_ty = self.expression(payload, scope);
                    self.require(&payload_ty, &Type::Bytes, payload.span);
                }
                let timeout_ty = self.expression(timeout, scope);
                self.require(&timeout_ty, &Type::Int, timeout.span);
                let then_arg_types: Vec<Type> = then_args
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();

                if let Some(&then_sym) = self.handlers.get(&then.text) {
                    self.references.push(Reference {
                        source: self.source_id(),
                        span: then.span,
                        symbol: then_sym,
                    });
                    if let Type::Message {
                        parameters, kind, ..
                    } = self.symbols[then_sym].ty.clone()
                    {
                        if kind != HandlerKind::Reply || parameters.len() < 2 {
                            self.error(
                                "T018",
                                "'then:' handler must be declared with 'on reply'",
                                then.span,
                            );
                        } else {
                            if parameters[0].1 != Type::RequestId {
                                self.error(
                                    "T005",
                                    format!(
                                        "completion handler '{}' first parameter must be 'req', found {}",
                                        then.text, parameters[0].1
                                    ),
                                    then.span,
                                );
                            }
                            let expected_ctx = &parameters[1..parameters.len() - 1];
                            if then_args.len() != expected_ctx.len() {
                                self.error(
                                    "T013",
                                    format!(
                                        "completion handler '{}' expects {} context argument(s), found {}",
                                        then.text,
                                        expected_ctx.len(),
                                        then_args.len()
                                    ),
                                    then.span,
                                );
                            }
                            for ((actual, (_, expected)), arg) in
                                then_arg_types.iter().zip(expected_ctx).zip(then_args)
                            {
                                self.require(actual, expected, arg.span);
                            }
                            let reply_param = &parameters[parameters.len() - 1].1;
                            self.require(
                                reply_param,
                                &Type::Reply(Box::new(Type::Bytes)),
                                then.span,
                            );
                        }
                    }
                } else if !then.text.is_empty() {
                    self.error(
                        "T018",
                        format!("unknown completion handler '{}'", then.text),
                        then.span,
                    );
                }
                Type::RequestId
            }
            _ => unreachable!("non-effect expression passed to check_effect_expr"),
        }
    }
}
