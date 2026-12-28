use crate::lower::*;

/// Borrowed call-site inputs for lowering a polymorphic `service` send.
struct ServiceSendSpec<'a> {
    service_name: &'a str,
    pid_reg: Register,
    tag_reg: Register,
    message: &'a str,
    arguments: &'a [Register],
    result_ty: ValueType,
}

/// Borrowed call-site inputs for lowering a polymorphic `service` request/ask.
pub(crate) struct ServiceAskSpec<'a> {
    pub(crate) service_name: &'a str,
    pub(crate) span: Span,
    pub(crate) target_reg: Register,
    pub(crate) message: &'a str,
    pub(crate) callback: usize,
    pub(crate) timeout: Register,
    pub(crate) arguments: &'a [Register],
    pub(crate) context: &'a [Register],
    pub(crate) result_ty: ValueType,
}

impl Lowerer<'_> {
    pub(crate) fn lower_spawn_arg(&mut self, arg: &Expr) -> Result<Register, String> {
        let reg = self.expression(arg)?;
        let Some((service_name, concrete_actor)) = self
            .service_injections
            .and_then(|map| map.get(&(self.source, arg.span)))
        else {
            return Ok(reg);
        };
        let tag = self
            .service_plan
            .ok_or("missing service dispatch plan")?
            .tag_for(service_name, concrete_actor)?;
        let schema = schema::ensure_service_pid_record(&mut self.schemas)?;
        let tag_reg = self.push(ValueType::Int, Operation::Constant(tag))?;
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: vec![reg, tag_reg],
            },
        )
    }

    fn emit_concrete_send(
        &mut self,
        target_actor: &str,
        pid_reg: Register,
        message: &str,
        arguments: &[Register],
        result_ty: ValueType,
    ) -> Result<Register, String> {
        if target_actor == self.actor_name {
            let handler = *self.handlers.get(message).ok_or("unknown send target")?;
            self.push(
                result_ty,
                Operation::Send {
                    target: pid_reg,
                    handler,
                    arguments: arguments.to_vec(),
                },
            )
        } else {
            let (actor_idx, ext_actor) = self
                .external_actors
                .iter()
                .enumerate()
                .find(|(_, ext)| ext.name == target_actor)
                .ok_or("unknown external send actor")?;
            let handler = ext_actor
                .handlers
                .iter()
                .position(|h| h.name == message)
                .ok_or("unknown external send handler")?;
            self.push(
                result_ty,
                Operation::SendActor {
                    target: pid_reg,
                    actor: actor_idx,
                    handler,
                    arguments: arguments.to_vec(),
                },
            )
        }
    }

    pub(crate) fn lower_service_send(
        &mut self,
        service_name: &str,
        span: Span,
        target_reg: Register,
        message: &str,
        arguments: &[Register],
        result_ty: ValueType,
    ) -> Result<Register, String> {
        let plan = self.service_plan.ok_or("missing service dispatch plan")?;
        let candidates: Vec<String> = plan
            .candidates_at(self.source, span)
            .ok_or("unresolved service call candidates")?
            .to_vec();
        let pid_reg = self.push(
            ValueType::Pid,
            Operation::RecordField {
                value: target_reg,
                field: 0,
            },
        )?;
        if candidates.len() == 1 {
            return self.emit_concrete_send(&candidates[0], pid_reg, message, arguments, result_ty);
        }
        let tag_reg = self.push(
            ValueType::Int,
            Operation::RecordField {
                value: target_reg,
                field: 1,
            },
        )?;
        let spec = ServiceSendSpec {
            service_name,
            pid_reg,
            tag_reg,
            message,
            arguments,
            result_ty,
        };
        self.lower_service_send_chain(&spec, &candidates)
    }

    fn lower_service_send_chain(
        &mut self,
        spec: &ServiceSendSpec<'_>,
        candidates: &[String],
    ) -> Result<Register, String> {
        let (first, rest) = candidates
            .split_first()
            .ok_or("empty service dispatch candidates")?;
        if rest.is_empty() {
            return self.emit_concrete_send(
                first,
                spec.pid_reg,
                spec.message,
                spec.arguments,
                spec.result_ty,
            );
        }
        let tag = self
            .service_plan
            .ok_or("missing service dispatch plan")?
            .tag_for(spec.service_name, first)?;
        let expected = self.push(ValueType::Int, Operation::Constant(tag))?;
        let cond = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, spec.tag_reg, expected),
        )?;
        self.lower_branch_with(
            cond,
            &[],
            |this| {
                this.emit_concrete_send(
                    first,
                    spec.pid_reg,
                    spec.message,
                    spec.arguments,
                    spec.result_ty,
                )
            },
            |this| this.lower_service_send_chain(spec, rest),
        )
    }

    fn emit_concrete_ask(
        &mut self,
        target_actor: &str,
        pid_reg: Register,
        spec: &ServiceAskSpec<'_>,
    ) -> Result<Register, String> {
        if target_actor == self.actor_name {
            let handler = *self
                .handlers
                .get(spec.message)
                .ok_or("unknown request message")?;
            self.push(
                spec.result_ty,
                Operation::Request {
                    target: pid_reg,
                    handler,
                    callback: spec.callback,
                    timeout: spec.timeout,
                    arguments: spec.arguments.to_vec(),
                    context: spec.context.to_vec(),
                },
            )
        } else {
            let (actor_idx, ext_actor) = self
                .external_actors
                .iter()
                .enumerate()
                .find(|(_, ext)| ext.name == target_actor)
                .ok_or("unknown external request actor")?;
            let handler = ext_actor
                .handlers
                .iter()
                .position(|h| h.name == spec.message)
                .ok_or("unknown external request handler")?;
            self.push(
                spec.result_ty,
                Operation::RequestActor {
                    target: pid_reg,
                    actor: actor_idx,
                    handler,
                    callback: spec.callback,
                    timeout: spec.timeout,
                    arguments: spec.arguments.to_vec(),
                    context: spec.context.to_vec(),
                },
            )
        }
    }

    pub(crate) fn lower_service_ask(
        &mut self,
        spec: &ServiceAskSpec<'_>,
    ) -> Result<Register, String> {
        let plan = self.service_plan.ok_or("missing service dispatch plan")?;
        let candidates: Vec<String> = plan
            .candidates_at(self.source, spec.span)
            .ok_or("unresolved service call candidates")?
            .to_vec();
        let pid_reg = self.push(
            ValueType::Pid,
            Operation::RecordField {
                value: spec.target_reg,
                field: 0,
            },
        )?;
        if candidates.len() == 1 {
            return self.emit_concrete_ask(&candidates[0], pid_reg, spec);
        }
        let tag_reg = self.push(
            ValueType::Int,
            Operation::RecordField {
                value: spec.target_reg,
                field: 1,
            },
        )?;
        self.lower_service_ask_chain(spec, &candidates, pid_reg, tag_reg)
    }

    fn lower_service_ask_chain(
        &mut self,
        spec: &ServiceAskSpec<'_>,
        candidates: &[String],
        pid_reg: Register,
        tag_reg: Register,
    ) -> Result<Register, String> {
        let (first, rest) = candidates
            .split_first()
            .ok_or("empty service dispatch candidates")?;
        if rest.is_empty() {
            return self.emit_concrete_ask(first, pid_reg, spec);
        }
        let tag = self
            .service_plan
            .ok_or("missing service dispatch plan")?
            .tag_for(spec.service_name, first)?;
        let expected = self.push(ValueType::Int, Operation::Constant(tag))?;
        let cond = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, tag_reg, expected),
        )?;
        self.lower_branch_with(
            cond,
            &[],
            |this| this.emit_concrete_ask(first, pid_reg, spec),
            |this| this.lower_service_ask_chain(spec, rest, pid_reg, tag_reg),
        )
    }
}
