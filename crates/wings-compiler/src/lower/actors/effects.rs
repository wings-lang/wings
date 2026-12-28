use crate::lower::*;

impl Lowerer<'_> {
    pub(crate) fn lower_effect_expr(&mut self, expression: &Expr) -> Result<Register, String> {
        match &expression.kind {
            ExprKind::Send {
                target,
                message,
                arguments,
                fallible,
            } => {
                let result_ty = if *fallible {
                    ValueType::Int
                } else {
                    ValueType::Unit
                };
                let raw = if let Some(service_name) = self
                    .target_services
                    .and_then(|map| map.get(&(self.source, expression.span)))
                    .cloned()
                {
                    let target_reg = self.expression(target)?;
                    let arg_regs: Vec<Register> = arguments
                        .iter()
                        .map(|a| self.expression(a))
                        .collect::<Result<_, _>>()?;
                    let flattened = self.message_arguments(arg_regs)?;
                    self.lower_service_send(
                        &service_name,
                        expression.span,
                        target_reg,
                        &message.text,
                        &flattened,
                        result_ty,
                    )?
                } else {
                    let target_actor = self
                        .target_actors
                        .and_then(|map| map.get(&(self.source, expression.span)))
                        .map(String::as_str)
                        .ok_or("unresolved message target")?;
                    if target_actor == self.actor_name {
                        let handler = *self
                            .handlers
                            .get(message.text.as_str())
                            .ok_or("unknown send target")?;
                        if matches!(target.kind, ExprKind::SelfPid) {
                            let arg_regs: Vec<Register> = arguments
                                .iter()
                                .map(|a| self.expression(a))
                                .collect::<Result<_, _>>()?;
                            let flattened = self.message_arguments(arg_regs)?;
                            self.push(
                                result_ty,
                                Operation::SendSelf {
                                    handler,
                                    arguments: flattened,
                                },
                            )?
                        } else {
                            let target_reg = self.expression(target)?;
                            let arg_regs: Vec<Register> = arguments
                                .iter()
                                .map(|a| self.expression(a))
                                .collect::<Result<_, _>>()?;
                            let flattened = self.message_arguments(arg_regs)?;
                            self.push(
                                result_ty,
                                Operation::Send {
                                    target: target_reg,
                                    handler,
                                    arguments: flattened,
                                },
                            )?
                        }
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
                            .position(|h| h.name == message.text)
                            .ok_or("unknown external send handler")?;
                        let target_reg = self.expression(target)?;
                        let arg_regs: Vec<Register> = arguments
                            .iter()
                            .map(|a| self.expression(a))
                            .collect::<Result<_, _>>()?;
                        let flattened = self.message_arguments(arg_regs)?;
                        self.push(
                            result_ty,
                            Operation::SendActor {
                                target: target_reg,
                                actor: actor_idx,
                                handler,
                                arguments: flattened,
                            },
                        )?
                    }
                };
                if *fallible {
                    self.synthesize_submit_from_raw(raw, ValueType::Unit)
                } else {
                    Ok(raw)
                }
            }
            ExprKind::SendAfter {
                target,
                delay,
                message,
                arguments,
                fallible,
            } => {
                let target_actor = self
                    .target_actors
                    .and_then(|map| map.get(&(self.source, expression.span)))
                    .map(String::as_str)
                    .ok_or("unresolved message target")?;
                let result_ty = if *fallible {
                    ValueType::Int
                } else {
                    ValueType::RequestId
                };
                let raw = if target_actor == self.actor_name {
                    let handler = *self
                        .handlers
                        .get(message.text.as_str())
                        .ok_or("unknown send_after target")?;
                    if matches!(target.kind, ExprKind::SelfPid) {
                        let delay_reg = self.expression(delay)?;
                        let arg_regs: Vec<Register> = arguments
                            .iter()
                            .map(|a| self.expression(a))
                            .collect::<Result<_, _>>()?;
                        let flattened = self.message_arguments(arg_regs)?;
                        self.push(
                            result_ty,
                            Operation::SendAfterSelf {
                                handler,
                                delay: delay_reg,
                                arguments: flattened,
                            },
                        )?
                    } else {
                        let target_reg = self.expression(target)?;
                        let delay_reg = self.expression(delay)?;
                        let arg_regs: Vec<Register> = arguments
                            .iter()
                            .map(|a| self.expression(a))
                            .collect::<Result<_, _>>()?;
                        let flattened = self.message_arguments(arg_regs)?;
                        self.push(
                            result_ty,
                            Operation::SendAfter {
                                target: target_reg,
                                handler,
                                delay: delay_reg,
                                arguments: flattened,
                            },
                        )?
                    }
                } else {
                    let (actor_idx, ext_actor) = self
                        .external_actors
                        .iter()
                        .enumerate()
                        .find(|(_, ext)| ext.name == target_actor)
                        .ok_or("unknown external send_after actor")?;
                    let handler = ext_actor
                        .handlers
                        .iter()
                        .position(|h| h.name == message.text)
                        .ok_or("unknown external send_after handler")?;
                    let target_reg = self.expression(target)?;
                    let delay_reg = self.expression(delay)?;
                    let arg_regs: Vec<Register> = arguments
                        .iter()
                        .map(|a| self.expression(a))
                        .collect::<Result<_, _>>()?;
                    let flattened = self.message_arguments(arg_regs)?;
                    self.push(
                        result_ty,
                        Operation::SendAfterActor {
                            target: target_reg,
                            actor: actor_idx,
                            handler,
                            delay: delay_reg,
                            arguments: flattened,
                        },
                    )?
                };
                if *fallible {
                    self.synthesize_submit_from_raw(raw, ValueType::RequestId)
                } else {
                    Ok(raw)
                }
            }
            ExprKind::Monitor { target, handler } => {
                let target_reg = self.expression(target)?;
                let handler_idx = *self
                    .handlers
                    .get(handler.text.as_str())
                    .ok_or("unknown monitor handler")?;
                self.push(
                    ValueType::RequestId,
                    Operation::Monitor {
                        target: target_reg,
                        handler: handler_idx,
                    },
                )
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
                let target_reg = self.expression(target)?;
                let callback = *self
                    .handlers
                    .get(then.text.as_str())
                    .ok_or("unknown completion handler")?;
                let arg_regs: Vec<Register> = arguments
                    .iter()
                    .map(|a| self.expression(a))
                    .collect::<Result<_, _>>()?;
                let timeout_reg = self.expression(timeout)?;
                let context: Vec<Register> = then_args
                    .iter()
                    .map(|a| self.expression(a))
                    .collect::<Result<_, _>>()?;
                let flattened = self.message_arguments(arg_regs)?;
                let result_ty = if *fallible {
                    ValueType::Int
                } else {
                    ValueType::RequestId
                };
                let raw = if let Some(service_name) = self
                    .target_services
                    .and_then(|map| map.get(&(self.source, expression.span)))
                    .cloned()
                {
                    self.lower_service_ask(&super::service_dispatch::ServiceAskSpec {
                        service_name: &service_name,
                        span: expression.span,
                        target_reg,
                        message: &message.text,
                        callback,
                        timeout: timeout_reg,
                        arguments: &flattened,
                        context: &context,
                        result_ty,
                    })?
                } else {
                    let target_actor = self
                        .target_actors
                        .and_then(|map| map.get(&(self.source, expression.span)))
                        .map(String::as_str)
                        .ok_or("unresolved message target")?;
                    if target_actor == self.actor_name {
                        let handler = *self
                            .handlers
                            .get(message.text.as_str())
                            .ok_or("unknown request message")?;
                        self.push(
                            result_ty,
                            Operation::Request {
                                target: target_reg,
                                handler,
                                callback,
                                timeout: timeout_reg,
                                arguments: flattened,
                                context,
                            },
                        )?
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
                            .position(|h| h.name == message.text)
                            .ok_or("unknown external request handler")?;
                        self.push(
                            result_ty,
                            Operation::RequestActor {
                                target: target_reg,
                                actor: actor_idx,
                                handler,
                                callback,
                                timeout: timeout_reg,
                                arguments: flattened,
                                context,
                            },
                        )?
                    }
                };
                if *fallible {
                    self.synthesize_submit_from_raw(raw, ValueType::RequestId)
                } else {
                    Ok(raw)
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
                let cap_reg = self.expression(capability)?;
                let payload_reg = if *native {
                    self.native_payload(payload)?
                } else {
                    self.expression(payload)?
                };
                let timeout_reg = self.expression(timeout)?;
                let context: Vec<Register> = then_args
                    .iter()
                    .map(|a| self.expression(a))
                    .collect::<Result<_, _>>()?;
                let callback = *self
                    .handlers
                    .get(then.text.as_str())
                    .ok_or("unknown completion handler")?;
                if let ExprKind::String(name) = &capability.kind
                    && self.reject_host == Some(name.as_str())
                {
                    return self.push(ValueType::RequestId, Operation::Fail(None));
                }
                let arguments = vec![cap_reg, payload_reg];
                let operation = if let Some(mock) = self.mock_host {
                    let (actor, external) = self
                        .external_actors
                        .iter()
                        .enumerate()
                        .find(|(_, actor)| actor.name == mock)
                        .ok_or("missing mock host actor")?;
                    let handler = external
                        .handlers
                        .iter()
                        .position(|handler| handler.name == "request")
                        .ok_or("missing mock host request handler")?;
                    let target = self.push(
                        ValueType::Pid,
                        Operation::SpawnActor {
                            actor,
                            arguments: Vec::new(),
                        },
                    )?;
                    Operation::RequestActor {
                        target,
                        actor,
                        handler,
                        callback,
                        timeout: timeout_reg,
                        arguments,
                        context,
                    }
                } else {
                    Operation::AsyncHostcall {
                        callback,
                        timeout: timeout_reg,
                        arguments,
                        context,
                    }
                };
                self.push(ValueType::RequestId, operation)
            }
            _ => unreachable!("non-effect expression passed to lower_effect_expr"),
        }
    }

    fn native_payload(&mut self, payload: &Expr) -> Result<Register, String> {
        let ExprKind::StaticCall {
            method, arguments, ..
        } = &payload.kind
        else {
            return Err("expected a native call".into());
        };
        let mut frame = self.push(
            ValueType::BytesRef,
            Operation::BytesLiteral(format!("{}\0", method.text).into_bytes()),
        )?;
        for argument in arguments {
            let value = self.expression(argument)?;
            let encoded = match self.instructions[value].ty {
                ValueType::Int => {
                    let bytes = self.native_integer(value)?;
                    frame = self.push(ValueType::BytesRef, Operation::ConcatBytes(frame, bytes))?;
                    continue;
                }
                ValueType::Float => {
                    let json = self.push(ValueType::JsonRef, Operation::JsonFloat(value))?;
                    let text = self.push(ValueType::StringRef, Operation::JsonRender(json))?;
                    self.push(ValueType::BytesRef, Operation::StringBytes(text))?
                }
                ValueType::StringRef => {
                    self.push(ValueType::BytesRef, Operation::StringBytes(value))?
                }
                ValueType::BytesRef => value,
                _ => return Err("invalid native argument type".into()),
            };
            let len = self.push(ValueType::Int, Operation::BytesLen(encoded))?;
            let length = self.native_integer(len)?;
            frame = self.push(ValueType::BytesRef, Operation::ConcatBytes(frame, length))?;
            frame = self.push(ValueType::BytesRef, Operation::ConcatBytes(frame, encoded))?;
            let nul = self.push(ValueType::BytesRef, Operation::BytesLiteral(vec![0]))?;
            frame = self.push(ValueType::BytesRef, Operation::ConcatBytes(frame, nul))?;
        }
        Ok(frame)
    }

    fn native_integer(&mut self, value: Register) -> Result<Register, String> {
        let empty = self.push(ValueType::BytesRef, Operation::BytesLiteral(vec![0; 8]))?;
        let offset = self.push(ValueType::Int, Operation::Constant(0))?;
        self.push(
            ValueType::BytesRef,
            Operation::ReplaceI64Be([empty, offset, value]),
        )
    }
}
