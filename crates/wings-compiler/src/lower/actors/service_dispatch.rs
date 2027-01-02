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
    pub(crate) fn wrap_service_injection(
        &mut self,
        span: Span,
        reg: Register,
    ) -> Result<Register, String> {
        let Some((service_name, concrete_actor)) = self
            .service_injections
            .and_then(|map| map.get(&(self.source, span)))
            .cloned()
        else {
            return Ok(reg);
        };
        let tag = self
            .service_plan
            .ok_or("missing service dispatch plan")?
            .tag_for(&service_name, &concrete_actor)?;
        let svc_schema = schema::ensure_service_pid_record(&mut self.schemas)?;
        let optional_source = self
            .optional_service_injections
            .is_some_and(|set| set.contains(&(self.source, span)));
        if optional_source {
            let opt_ty = schema::ensure_opt_record(
                ValueType::RecordRef(svc_schema),
                &mut self.schemas,
                &mut self.opt_schemas,
            )?;
            let ValueType::RecordRef(opt_schema) = opt_ty else {
                unreachable!();
            };
            let null_pid = self.push(ValueType::Pid, Operation::NullPid)?;
            let is_null = self.push(
                ValueType::Bool,
                Operation::Compare(Comparison::Equal, reg, null_pid),
            )?;
            return self.lower_branch_with(
                is_null,
                &[],
                |this| {
                    let f = this.push(ValueType::Bool, Operation::Constant(0))?;
                    let default_svc = this.default_value_for(ValueType::RecordRef(svc_schema))?;
                    this.push(
                        opt_ty,
                        Operation::RecordNew {
                            schema: opt_schema,
                            arguments: vec![f, default_svc],
                        },
                    )
                },
                |this| {
                    let t = this.push(ValueType::Bool, Operation::Constant(1))?;
                    let tag_reg = this.push(ValueType::Int, Operation::Constant(tag))?;
                    let svc_reg = this.push(
                        ValueType::RecordRef(svc_schema),
                        Operation::RecordNew {
                            schema: svc_schema,
                            arguments: vec![reg, tag_reg],
                        },
                    )?;
                    this.push(
                        opt_ty,
                        Operation::RecordNew {
                            schema: opt_schema,
                            arguments: vec![t, svc_reg],
                        },
                    )
                },
            );
        }
        let tag_reg = self.push(ValueType::Int, Operation::Constant(tag))?;
        self.push(
            ValueType::RecordRef(svc_schema),
            Operation::RecordNew {
                schema: svc_schema,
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
        let (target, handler) = if target_actor == self.actor_name {
            let handler = *self.handlers.get(message).ok_or("unknown send target")?;
            (SendTarget::Pid(PidTarget::Local(pid_reg)), handler)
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
            (
                SendTarget::Pid(PidTarget::External {
                    actor: actor_idx,
                    pid: pid_reg,
                }),
                handler,
            )
        };
        self.push(
            result_ty,
            Operation::Send {
                target,
                handler,
                arguments: arguments.to_vec(),
            },
        )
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
        let (target, handler) = if target_actor == self.actor_name {
            let handler = *self
                .handlers
                .get(spec.message)
                .ok_or("unknown request message")?;
            (PidTarget::Local(pid_reg), handler)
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
            (
                PidTarget::External {
                    actor: actor_idx,
                    pid: pid_reg,
                },
                handler,
            )
        };
        self.push(
            spec.result_ty,
            Operation::Request {
                target,
                handler,
                callback: spec.callback,
                timeout: spec.timeout,
                arguments: spec.arguments.to_vec(),
                context: spec.context.to_vec(),
            },
        )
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
