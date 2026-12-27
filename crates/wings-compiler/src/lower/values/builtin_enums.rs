use crate::lower::*;

pub(crate) struct HandlerParamBridge {
    pub(crate) source_parameters: Vec<(String, ValueType)>,
    pub(crate) context_types: Vec<ValueType>,
    pub(crate) reply_bridge: Option<(String, ValueType)>,
    pub(crate) monitor_bridge: Option<String>,
}

pub(crate) fn resolve_handler_params(
    signature: &wings_sema::HandlerSignature,
    records: &mut Vec<wings_abi::RecordSchema>,
    list_schemas: &mut Vec<ValueType>,
    map_schemas: &mut Vec<wings_abi::MapSchema>,
    opt_schemas: &mut Vec<(ValueType, u16)>,
) -> Result<HandlerParamBridge, String> {
    let mut reply_bridge = None;
    let mut monitor_bridge = None;
    let mut context_types = Vec::new();
    let source_parameters = match signature.kind {
        wings_sema::HandlerKind::Reply if signature.parameters.len() >= 2 => {
            let last = signature.parameters.len() - 1;
            let Type::Reply(inner) = &signature.parameters[last].1 else {
                return Err("on reply handler requires Reply<T> final parameter".into());
            };
            let inner_vty = schema::sema_type_to_value_type_mut(
                inner,
                records,
                list_schemas,
                map_schemas,
                opt_schemas,
            )?;
            let res_name = positional_parameter_name(&signature.parameters[last].0, last);
            reply_bridge = Some((res_name, inner_vty));
            let mut params = vec![
                (
                    positional_parameter_name(&signature.parameters[0].0, 0),
                    ValueType::RequestId,
                ),
                ("$status".to_owned(), ValueType::Int),
                ("$value".to_owned(), inner_vty),
            ];
            for (index, (name, ty)) in signature.parameters[1..last].iter().enumerate() {
                let ctx_vty = schema::sema_type_to_value_type_mut(
                    ty,
                    records,
                    list_schemas,
                    map_schemas,
                    opt_schemas,
                )?;
                context_types.push(ctx_vty);
                params.push((positional_parameter_name(name, index + 1), ctx_vty));
            }
            params
        }
        wings_sema::HandlerKind::Down if signature.parameters.len() == 2 => {
            let reason_name = positional_parameter_name(&signature.parameters[1].0, 1);
            monitor_bridge = Some(reason_name);
            vec![
                (
                    positional_parameter_name(&signature.parameters[0].0, 0),
                    ValueType::Pid,
                ),
                ("$reason_code".to_owned(), ValueType::Int),
            ]
        }
        _ => signature
            .parameters
            .iter()
            .enumerate()
            .map(|(index, (name, ty))| {
                Ok((
                    positional_parameter_name(name, index),
                    schema::sema_type_to_value_type_mut(
                        ty,
                        records,
                        list_schemas,
                        map_schemas,
                        opt_schemas,
                    )?,
                ))
            })
            .collect::<Result<Vec<_>, String>>()?,
    };
    Ok(HandlerParamBridge {
        source_parameters,
        context_types,
        reply_bridge,
        monitor_bridge,
    })
}

pub(crate) fn exit_reason_tag(variant: &str) -> Result<i64, String> {
    match variant {
        "Normal" => Ok(0),
        "Fault" => Ok(1),
        "OutOfMemory" => Ok(2),
        "BudgetExceeded" => Ok(3),
        "Killed" => Ok(4),
        _ => Err(format!("unknown ExitReason variant '{variant}'")),
    }
}

pub(crate) fn reply_tag(variant: &str) -> Result<i64, String> {
    match variant {
        "Ok" => Ok(0),
        "Timeout" => Ok(1),
        "Dead" => Ok(2),
        "Failed" => Ok(3),
        "Cancelled" => Ok(4),
        _ => Err(format!("unknown Reply variant '{variant}'")),
    }
}

pub(crate) fn submit_tag(variant: &str) -> Result<i64, String> {
    match variant {
        "Ok" => Ok(0),
        "TargetFull" => Ok(1),
        "TargetDead" => Ok(2),
        "LocalQuota" => Ok(3),
        "Rejected" => Ok(4),
        _ => Err(format!("unknown Submit variant '{variant}'")),
    }
}

impl Lowerer<'_> {
    pub(crate) fn lower_exit_reason_construct(
        &mut self,
        variant: &str,
        msg: Option<Register>,
    ) -> Result<Register, String> {
        let schema = schema::ensure_exit_reason_record(&mut self.records)?;
        let tag = self.push(
            ValueType::Int,
            Operation::Constant(exit_reason_tag(variant)?),
        )?;
        let msg_reg = match msg {
            Some(r) => self.coerce_value(r, ValueType::StringRef)?,
            None => self.push(
                ValueType::StringRef,
                Operation::StringLiteral(String::new()),
            )?,
        };
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: vec![tag, msg_reg],
            },
        )
    }

    pub(crate) fn lower_reply_construct(
        &mut self,
        variant: &str,
        ok_val: Option<Register>,
        failed_reason: Option<Register>,
        inner_ty: ValueType,
    ) -> Result<Register, String> {
        let schema = schema::ensure_reply_record(inner_ty, &mut self.records)?;
        let tag = self.push(ValueType::Int, Operation::Constant(reply_tag(variant)?))?;
        let payload = match ok_val {
            Some(r) => self.coerce_value(r, inner_ty)?,
            None => self.default_value_for(inner_ty)?,
        };
        let reason = match failed_reason {
            Some(r) => r,
            None => self.lower_exit_reason_construct("Normal", None)?,
        };
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: vec![tag, payload, reason],
            },
        )
    }

    pub(crate) fn lower_submit_construct(
        &mut self,
        variant: &str,
        ok_val: Option<Register>,
        inner_ty: ValueType,
    ) -> Result<Register, String> {
        let schema = schema::ensure_submit_record(inner_ty, &mut self.records)?;
        let tag = self.push(ValueType::Int, Operation::Constant(submit_tag(variant)?))?;
        let payload = match ok_val {
            Some(r) => self.coerce_value(r, inner_ty)?,
            None => self.default_value_for(inner_ty)?,
        };
        self.push(
            ValueType::RecordRef(schema),
            Operation::RecordNew {
                schema,
                arguments: vec![tag, payload],
            },
        )
    }

    /// Synthesizes a `Submit<T>` record from a fallible effect's raw `i64`
    /// result (`>= 0` = admitted payload, negative = `SUBMIT_REJECT_*` code).
    pub(crate) fn synthesize_submit_from_raw(
        &mut self,
        raw: Register,
        inner_ty: ValueType,
    ) -> Result<Register, String> {
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let is_ok = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::GreaterEqual, raw, zero),
        )?;
        self.lower_branch_with(
            is_ok,
            &[],
            |this| {
                let ok_val = match inner_ty {
                    ValueType::Unit => this.push(ValueType::Unit, Operation::Constant(0))?,
                    ValueType::RequestId => {
                        this.push(ValueType::RequestId, Operation::IntToRequestId(raw))?
                    }
                    _ => raw,
                };
                this.lower_submit_construct("Ok", Some(ok_val), inner_ty)
            },
            |this| {
                let full = this.push(
                    ValueType::Int,
                    Operation::Constant(wings_abi::SUBMIT_REJECT_TARGET_FULL),
                )?;
                let is_full = this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, raw, full),
                )?;
                this.lower_branch_with(
                    is_full,
                    &[],
                    |b| b.lower_submit_construct("TargetFull", None, inner_ty),
                    |b| {
                        let dead = b.push(
                            ValueType::Int,
                            Operation::Constant(wings_abi::SUBMIT_REJECT_TARGET_DEAD),
                        )?;
                        let is_dead = b.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, raw, dead),
                        )?;
                        b.lower_branch_with(
                            is_dead,
                            &[],
                            |c| c.lower_submit_construct("TargetDead", None, inner_ty),
                            |c| {
                                let quota = c.push(
                                    ValueType::Int,
                                    Operation::Constant(wings_abi::SUBMIT_REJECT_LOCAL_QUOTA),
                                )?;
                                let is_quota = c.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, raw, quota),
                                )?;
                                c.lower_branch_with(
                                    is_quota,
                                    &[],
                                    |d| d.lower_submit_construct("LocalQuota", None, inner_ty),
                                    |d| d.lower_submit_construct("Rejected", None, inner_ty),
                                )
                            },
                        )
                    },
                )
            },
        )
    }

    /// Synthesizes an `ExitReason` record from a runtime monitor status code.
    pub(crate) fn synthesize_exit_reason_from_code(
        &mut self,
        code: Register,
    ) -> Result<Register, String> {
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let is_normal = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, code, zero),
        )?;
        self.lower_branch_with(
            is_normal,
            &[],
            |this| this.lower_exit_reason_construct("Normal", None),
            |this| {
                let oom_code = this.push(
                    ValueType::Int,
                    Operation::Constant(i64::from(wings_abi::STATUS_HEAP_EXHAUSTED)),
                )?;
                let is_oom = this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, code, oom_code),
                )?;
                this.lower_branch_with(
                    is_oom,
                    &[],
                    |b| b.lower_exit_reason_construct("OutOfMemory", None),
                    |b| {
                        let budget_code = b.push(
                            ValueType::Int,
                            Operation::Constant(i64::from(wings_abi::STATUS_BUDGET_EXHAUSTED)),
                        )?;
                        let is_budget = b.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, code, budget_code),
                        )?;
                        b.lower_branch_with(
                            is_budget,
                            &[],
                            |c| c.lower_exit_reason_construct("BudgetExceeded", None),
                            |c| {
                                let cancel_code = c.push(
                                    ValueType::Int,
                                    Operation::Constant(i64::from(wings_abi::STATUS_CANCELLED)),
                                )?;
                                let is_killed = c.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, code, cancel_code),
                                )?;
                                c.lower_branch_with(
                                    is_killed,
                                    &[],
                                    |d| d.lower_exit_reason_construct("Killed", None),
                                    |d| {
                                        let label = d.push(
                                            ValueType::StringRef,
                                            Operation::StringLiteral("fault".into()),
                                        )?;
                                        d.lower_exit_reason_construct("Fault", Some(label))
                                    },
                                )
                            },
                        )
                    },
                )
            },
        )
    }

    /// Synthesizes a `Reply<T>` record from the runtime completion `(status, value)` pair.
    pub(crate) fn synthesize_reply_from_status(
        &mut self,
        status: Register,
        value: Register,
        inner_ty: ValueType,
    ) -> Result<Register, String> {
        let zero = self.push(ValueType::Int, Operation::Constant(0))?;
        let is_ok = self.push(
            ValueType::Bool,
            Operation::Compare(Comparison::Equal, status, zero),
        )?;
        self.lower_branch_with(
            is_ok,
            &[],
            |this| this.lower_reply_construct("Ok", Some(value), None, inner_ty),
            |this| {
                let one = this.push(ValueType::Int, Operation::Constant(1))?;
                let is_timeout = this.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, status, one),
                )?;
                this.lower_branch_with(
                    is_timeout,
                    &[],
                    |b| b.lower_reply_construct("Timeout", None, None, inner_ty),
                    |b| {
                        let two = b.push(ValueType::Int, Operation::Constant(2))?;
                        let is_cancelled = b.push(
                            ValueType::Bool,
                            Operation::Compare(Comparison::Equal, status, two),
                        )?;
                        b.lower_branch_with(
                            is_cancelled,
                            &[],
                            |c| c.lower_reply_construct("Cancelled", None, None, inner_ty),
                            |c| {
                                let four = c.push(ValueType::Int, Operation::Constant(4))?;
                                let is_dead = c.push(
                                    ValueType::Bool,
                                    Operation::Compare(Comparison::Equal, status, four),
                                )?;
                                c.lower_branch_with(
                                    is_dead,
                                    &[],
                                    |d| d.lower_reply_construct("Dead", None, None, inner_ty),
                                    |d| {
                                        let msg = d.push(
                                            ValueType::StringRef,
                                            Operation::StringLiteral("failed".into()),
                                        )?;
                                        let reason =
                                            d.lower_exit_reason_construct("Fault", Some(msg))?;
                                        d.lower_reply_construct(
                                            "Failed",
                                            None,
                                            Some(reason),
                                            inner_ty,
                                        )
                                    },
                                )
                            },
                        )
                    },
                )
            },
        )
    }
}
