use super::*;

impl Checker {
    pub(crate) fn host_requirement(&mut self, capability: &Expr, asynchronous: bool) {
        if let ExprKind::String(name) = &capability.kind
            && crate::project::valid_capability(name)
        {
            self.capabilities
                .entry((name.clone(), asynchronous))
                .or_insert(capability.span);
            return;
        }
        self.error("T019", "host capability must be a literal name (1..128 ASCII letters, digits, '.', '-' or '_')", capability.span);
    }

    fn resolve_effect_target(
        &mut self,
        target: &Expr,
        scope: &HashMap<String, usize>,
        bare_msg: &str,
    ) -> Option<String> {
        match self.expression(target, scope) {
            Type::Pid => {
                self.error("T018", bare_msg, target.span);
                None
            }
            Type::ActorPid(name) => Some(name),
            Type::Unknown => None,
            other => {
                self.error("T005", format!("expected pid, found {other}"), target.span);
                None
            }
        }
    }

    fn lookup_target_handler(
        &mut self,
        target_actor: &str,
        name: &str,
        span: Span,
    ) -> Option<usize> {
        self.actor_targets.insert(target_actor.to_owned());
        self.target_actors
            .insert((self.source_id(), span), target_actor.to_owned());
        if target_actor == self.current_actor {
            self.handlers.get(name).copied()
        } else {
            self.actor_handlers
                .get(target_actor)
                .and_then(|m| m.get(name))
                .copied()
        }
    }

    fn check_message_args(
        &mut self,
        target_actor: &str,
        message: &Name,
        parameters: &[(String, Type)],
        arguments: &[Expr],
        arg_types: &[Type],
        expr_span: Span,
    ) {
        if arguments.len() != parameters.len() {
            self.error(
                "T013",
                format!(
                    "message '{}' expects {} argument(s), found {}",
                    message.text,
                    parameters.len(),
                    arguments.len()
                ),
                expr_span,
            );
        }
        for ((actual, (_, expected)), arg) in arg_types.iter().zip(parameters).zip(arguments) {
            self.require(actual, expected, arg.span);
            self.check_cross_actor_struct(target_actor, expected, arg.span);
        }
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
                fallible,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "message send ('.tell(...)') is only supported in handlers",
                        expression.span,
                    );
                }
                let resolved_target = self.resolve_effect_target(
                    target,
                    scope,
                    "cannot send to a bare 'pid'; annotate the target as 'pid<Actor>'",
                );
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if let Some(target_actor) = resolved_target {
                    let msg_sym =
                        self.lookup_target_handler(&target_actor, &message.text, expression.span);
                    if let Some(sym) = msg_sym {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: message.span,
                            symbol: sym,
                        });
                        if let Type::Message {
                            parameters,
                            kind,
                            is_pub,
                            ..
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
                                HandlerKind::Message => {
                                    if !is_pub && !matches!(target.kind, ExprKind::SelfPid) {
                                        self.error(
                                            "T018",
                                            format!(
                                                "message handler '{}' is private; mark it 'pub on' to allow sending from outside 'self'",
                                                message.text
                                            ),
                                            message.span,
                                        );
                                    }
                                }
                            }
                            self.check_message_args(
                                &target_actor,
                                message,
                                &parameters,
                                arguments,
                                &arg_types,
                                expression.span,
                            );
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown message handler '{}'", message.text),
                            message.span,
                        );
                    }
                }
                if *fallible {
                    operations::TRY_TELL.result()
                } else {
                    operations::TELL.result()
                }
            }
            ExprKind::SendAfter {
                target,
                delay,
                message,
                arguments,
                fallible,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'send_after(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let resolved_target = self.resolve_effect_target(
                    target,
                    scope,
                    "cannot schedule a message to a bare 'pid'; annotate the target as 'pid<Actor>'",
                );
                let delay_ty = self.expression(delay, scope);
                self.require(&delay_ty, &Type::Duration, delay.span);
                let arg_types: Vec<Type> = arguments
                    .iter()
                    .map(|arg| self.expression(arg, scope))
                    .collect();
                if let Some(target_actor) = resolved_target {
                    let msg_sym =
                        self.lookup_target_handler(&target_actor, &message.text, expression.span);
                    if let Some(sym) = msg_sym {
                        self.references.push(Reference {
                            source: self.source_id(),
                            span: message.span,
                            symbol: sym,
                        });
                        if let Type::Message {
                            parameters,
                            kind,
                            is_pub,
                            ..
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
                                HandlerKind::Message => {
                                    if !is_pub && !matches!(target.kind, ExprKind::SelfPid) {
                                        self.error(
                                            "T018",
                                            format!(
                                                "message handler '{}' is private; mark it 'pub on' to allow scheduling from outside 'self'",
                                                message.text
                                            ),
                                            message.span,
                                        );
                                    }
                                }
                            }
                            self.check_message_args(
                                &target_actor,
                                message,
                                &parameters,
                                arguments,
                                &arg_types,
                                expression.span,
                            );
                        }
                    } else if !message.text.is_empty() {
                        self.error(
                            "T018",
                            format!("unknown message handler '{}'", message.text),
                            message.span,
                        );
                    }
                }
                if *fallible {
                    operations::TRY_SEND_AFTER.result()
                } else {
                    operations::SEND_AFTER.result()
                }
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
                operations::MONITOR.result()
            }
            ExprKind::Ask {
                target,
                message,
                arguments,
                timeout,
                then,
                then_args,
                fallible,
            } => {
                if !self.effects_allowed {
                    self.error(
                        "T018",
                        "'.ask(...)' is only supported in handlers",
                        expression.span,
                    );
                }
                let resolved_target = self.resolve_effect_target(
                    target,
                    scope,
                    "cannot send a request to a bare 'pid'; annotate the target as 'pid<Actor>'",
                );
                let timeout_ty = self.expression(timeout, scope);
                self.require(&timeout_ty, &Type::Duration, timeout.span);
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
                    let msg_sym =
                        self.lookup_target_handler(&target_actor, &message.text, expression.span);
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
                            is_pub,
                        } = self.symbols[msg_sym].ty.clone()
                        {
                            if kind != HandlerKind::Request || reply.is_none() {
                                self.error(
                                    "T018",
                                    "'.ask(...)' requires a handler that returns '-> type'",
                                    message.span,
                                );
                            } else {
                                if !is_pub && !matches!(target.kind, ExprKind::SelfPid) {
                                    self.error(
                                        "T018",
                                        format!(
                                            "request handler '{}' is private; mark it 'pub on' to allow calling from outside 'self'",
                                            message.text
                                        ),
                                        message.span,
                                    );
                                }
                                if let Some(ref rep_ty) = reply {
                                    self.check_cross_actor_struct(
                                        &target_actor,
                                        rep_ty,
                                        message.span,
                                    );
                                }
                                target_reply = reply.map(|b| *b);
                            }
                            self.check_message_args(
                                &target_actor,
                                message,
                                &parameters,
                                arguments,
                                &arg_types,
                                expression.span,
                            );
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
                if *fallible {
                    operations::TRY_ASK.result()
                } else {
                    operations::ASK.result()
                }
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
                self.require(&timeout_ty, &Type::Duration, timeout.span);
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
