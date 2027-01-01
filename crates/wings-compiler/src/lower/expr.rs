use super::*;

impl Lowerer<'_> {
    pub(super) fn expression(&mut self, expression: &Expr) -> Result<Register, String> {
        if self.expression_depth == 256 {
            return Err("expanded expression depth exceeds 256".into());
        }
        let prev_map_type = self.expected_map_type;
        if let Ok((k, v)) = self.resolve_map_span(expression.span) {
            self.expected_map_type = schema::ensure_map_schema(k, v, &mut self.schemas).ok();
        }
        let previous_offset = self.current_offset;
        self.current_offset = Some(expression.span.start);
        self.expression_depth += 1;
        let result = self.expression_inner(expression);
        self.expression_depth -= 1;
        self.expected_map_type = prev_map_type;
        self.current_offset = previous_offset;
        match result {
            Ok(reg) => self.wrap_service_injection(expression.span, reg),
            Err(err) => Err(err),
        }
    }

    fn expression_inner(&mut self, expression: &Expr) -> Result<Register, String> {
        match &expression.kind {
            ExprKind::Integer(value) | ExprKind::Duration(value) | ExprKind::Size(value) => {
                self.push(ValueType::Int, Operation::Constant(*value))
            }
            ExprKind::Float(value) => self.push(
                ValueType::Float,
                Operation::Constant(value.to_bits() as i64),
            ),
            ExprKind::String(value) => self.push(
                ValueType::StringRef,
                Operation::StringLiteral(value.clone()),
            ),
            ExprKind::InterpolatedString(parts) => self.lower_interpolated_string(parts),
            ExprKind::Bytes(bytes) => {
                self.push(ValueType::BytesRef, Operation::BytesLiteral(bytes.clone()))
            }
            ExprKind::Boolean(value) => {
                self.push(ValueType::Bool, Operation::Constant(i64::from(*value)))
            }
            ExprKind::Unit => self.push(ValueType::Unit, Operation::Constant(0)),
            ExprKind::Null => {
                let reg = self.push(ValueType::Pid, Operation::NullPid)?;
                self.null_regs.insert(reg);
                Ok(reg)
            }
            ExprKind::SelfPid => self.push(ValueType::Pid, Operation::SelfPid),
            ExprKind::Spawn { actor, arguments } => {
                let mut arg_regs: Vec<Register> = arguments
                    .iter()
                    .map(|a| self.expression(a))
                    .collect::<Result<_, _>>()?;
                if let Some(expected_tys) = self
                    .actor_init_sema_types
                    .and_then(|map| map.get(&actor.text))
                    .cloned()
                {
                    for (reg, expected_ty) in arg_regs.iter_mut().zip(&expected_tys) {
                        let target_vty = schema::sema_type_to_value_type_mut(
                            expected_ty,
                            &mut self.schemas,
                            &mut self.opt_schemas,
                        )?;
                        *reg = self.coerce_value(*reg, target_vty)?;
                    }
                }
                let mut flattened = self.message_arguments(arg_regs)?;
                let target = if actor.text == self.actor_name {
                    for (reg, expected_ty) in
                        flattened.iter_mut().zip(&self.init_param_types.clone())
                    {
                        *reg = self.coerce_value(*reg, *expected_ty)?;
                    }
                    ActorTarget::Local
                } else {
                    let idx = self
                        .external_actors
                        .iter()
                        .position(|ext| ext.name == actor.text)
                        .ok_or_else(|| {
                            format!(
                                "cross-actor spawn('{}') requires multi-actor build ('wings build-app')",
                                actor.text
                            )
                        })?;
                    ActorTarget::External(idx)
                };
                self.push(
                    ValueType::Pid,
                    Operation::Spawn {
                        target,
                        arguments: flattened,
                    },
                )
            }
            ExprKind::Name(name) => self.lower_name_expr(name),
            ExprKind::Map(entries) => self.lower_map_literal(entries, expression.span),
            ExprKind::List { elements, tail } => {
                let elem_vty = self.resolve_list_elem_span(expression.span)?;
                let mut elem_regs = Vec::with_capacity(elements.len());
                for elem in elements {
                    let reg = self.expression(elem)?;
                    elem_regs.push(self.coerce_value(reg, elem_vty)?);
                }
                let list_ty = schema::ensure_list_schema(elem_vty, &mut self.schemas)?;
                let mut acc = if let Some(tail_expr) = tail {
                    let tail_reg = self.expression(tail_expr)?;
                    self.coerce_value(tail_reg, list_ty)?
                } else {
                    self.push(list_ty, Operation::EmptyInts)?
                };
                let is_ref = elem_vty.is_reference();
                for &elem in elem_regs.iter().rev() {
                    let op = if is_ref {
                        Operation::PrependRef(elem, acc)
                    } else {
                        Operation::PrependInt(elem, acc)
                    };
                    acc = self.push(list_ty, op)?;
                }
                Ok(acc)
            }
            ExprKind::ListComprehension {
                binding,
                list,
                conditions,
                body,
            } => self.lower_list_comprehension(binding, list, conditions, body, expression.span),
            ExprKind::StructInit { name, base, fields } => {
                let schema = self
                    .schemas
                    .records
                    .iter()
                    .position(|r| r.name == name.text)
                    .ok_or("unknown struct schema")?;
                let mut evaluated_fields = HashMap::with_capacity(fields.len());
                for (field_name, field_expr) in fields {
                    let reg = self.expression(field_expr)?;
                    evaluated_fields.insert(field_name.text.as_str(), reg);
                }
                let base_reg = match base {
                    Some(base_expr) => Some(self.expression(base_expr)?),
                    None => None,
                };
                let schema_fields = self.schemas.records[schema].fields.clone();
                let mut arguments = Vec::with_capacity(schema_fields.len());
                for (idx, (field_name, field_ty)) in schema_fields.into_iter().enumerate() {
                    if let Some(&reg) = evaluated_fields.get(field_name.as_str()) {
                        arguments.push(self.coerce_value(reg, field_ty)?);
                    } else if let Some(base_val) = base_reg {
                        arguments.push(self.push(
                            field_ty,
                            Operation::RecordField {
                                value: base_val,
                                field: idx,
                            },
                        )?);
                    } else {
                        return Err(format!("missing field '{field_name}' in struct literal"));
                    }
                }
                self.push(
                    ValueType::RecordRef(schema as u16),
                    Operation::RecordNew {
                        schema: schema as u16,
                        arguments,
                    },
                )
            }
            ExprKind::Field { value, name } => {
                let value = self.expression(value)?;
                let ValueType::RecordRef(schema) = self.instructions[value].ty else {
                    return Err("expected struct value".into());
                };
                let (field, (_, ty)) = self.schemas.records[usize::from(schema)]
                    .fields
                    .iter()
                    .enumerate()
                    .find(|(_, (field, _))| field == &name.text)
                    .ok_or("unknown struct field")?;
                self.push(*ty, Operation::RecordField { value, field })
            }
            ExprKind::Path { namespace, member } => match namespace.text.as_str() {
                "ExitReason" => self.lower_exit_reason_construct(&member.text, None),
                "Reply" => {
                    let inner_ty = self.resolve_reply_inner_span(expression.span)?;
                    self.lower_reply_construct(&member.text, None, None, inner_ty)
                }
                "Submit" => {
                    let inner_ty = self.resolve_reply_inner_span(expression.span)?;
                    self.lower_submit_construct(&member.text, None, inner_ty)
                }
                _ => self.lower_enum_variant(&namespace.text, &member.text, Vec::new()),
            },
            ExprKind::StaticCall {
                namespace,
                method,
                arguments,
            } => {
                if method.text == "$decode" {
                    let text = self.expression(&arguments[0])?;
                    return self.decode_json(&namespace.text, text);
                }
                if namespace.text == "ExitReason" {
                    let arg = self.expression(&arguments[0])?;
                    return self.lower_exit_reason_construct(&method.text, Some(arg));
                }
                if namespace.text == "Reply" {
                    let arg = self.expression(&arguments[0])?;
                    return match method.text.as_str() {
                        "Ok" => {
                            let inner_ty = self.instructions[arg].ty;
                            self.lower_reply_construct("Ok", Some(arg), None, inner_ty)
                        }
                        "Failed" => {
                            let inner_ty = self.resolve_reply_inner_span(expression.span)?;
                            self.lower_reply_construct("Failed", None, Some(arg), inner_ty)
                        }
                        _ => Err("unsupported Reply constructor".into()),
                    };
                }
                if namespace.text == "Submit" {
                    let arg = self.expression(&arguments[0])?;
                    return match method.text.as_str() {
                        "Ok" => {
                            let inner_ty = self.instructions[arg].ty;
                            self.lower_submit_construct("Ok", Some(arg), inner_ty)
                        }
                        _ => Err("unsupported Submit constructor".into()),
                    };
                }
                if self
                    .enums
                    .is_some_and(|map| map.contains_key(&namespace.text))
                {
                    let variant_fields: Vec<(usize, ValueType)> = {
                        let layout = self.enum_layout(&namespace.text)?;
                        let variant = layout
                            .variants
                            .iter()
                            .find(|v| v.name == method.text)
                            .ok_or("unknown enum variant")?;
                        variant
                            .fields
                            .iter()
                            .map(|(_, slot, vty)| (*slot, *vty))
                            .collect()
                    };
                    let mut slot_values = Vec::with_capacity(arguments.len());
                    for (arg, (slot, vty)) in arguments.iter().zip(variant_fields) {
                        let reg = self.expression(arg)?;
                        slot_values.push((slot, vty, reg));
                    }
                    return self.lower_enum_variant(&namespace.text, &method.text, slot_values);
                }
                match (namespace.text.as_str(), method.text.as_str()) {
                    ("$tuple", _) => self.lower_tuple(arguments),
                    _ => self.lower_constructor(namespace, method, arguments),
                }
            }
            ExprKind::NamedStaticCall {
                namespace,
                method,
                fields,
            } => {
                if matches!(method.text.as_str(), "$object" | "$pack") {
                    return self.lower_packet(&method.text, fields);
                }
                let variant_fields = {
                    let layout = self.enum_layout(&namespace.text)?;
                    let variant = layout
                        .variants
                        .iter()
                        .find(|v| v.name == method.text)
                        .ok_or("unknown enum variant")?;
                    variant.fields.clone()
                };
                let mut slot_values = Vec::with_capacity(fields.len());
                for (field_name, value_expr) in fields {
                    let reg = self.expression(value_expr)?;
                    let (_, slot, vty) = variant_fields
                        .iter()
                        .find(|(opt_name, _, _)| {
                            opt_name.as_deref() == Some(field_name.text.as_str())
                        })
                        .ok_or("unknown enum variant field")?;
                    slot_values.push((*slot, *vty, reg));
                }
                self.lower_enum_variant(&namespace.text, &method.text, slot_values)
            }
            ExprKind::Closure { .. } => Err("escaping inline closure".into()),
            ExprKind::FunctionValue { function, captures } => {
                self.lower_function_value(function, captures)
            }
            ExprKind::Slice {
                receiver,
                start,
                end,
            } => self.lower_slice(receiver, start.as_deref(), end.as_deref()),
            ExprKind::MethodCall {
                receiver,
                method,
                arguments,
            } => self.lower_method(expression, receiver, method, arguments),
            ExprKind::Send { .. }
            | ExprKind::SendAfter { .. }
            | ExprKind::Monitor { .. }
            | ExprKind::Ask { .. }
            | ExprKind::HostcallAsync { .. } => self.lower_effect_expr(expression),
            ExprKind::Call { callee, arguments } => {
                if self
                    .opaque_types
                    .is_some_and(|set| set.contains(&callee.text))
                {
                    return self.expression(&arguments[0]);
                }
                if let Some(schema) = self
                    .schemas
                    .records
                    .iter()
                    .position(|record| record.name == callee.text)
                {
                    let schema_fields = self.schemas.records[schema].fields.clone();
                    let mut values = Vec::with_capacity(arguments.len());
                    for (index, value) in arguments.iter().enumerate() {
                        let target_ty = schema_fields
                            .get(index)
                            .ok_or("too many arguments in positional struct literal")?
                            .1;
                        let reg = self.expression(value)?;
                        values.push(self.coerce_value(reg, target_ty)?);
                    }
                    return self.push(
                        ValueType::RecordRef(schema as u16),
                        Operation::RecordNew {
                            schema: schema as u16,
                            arguments: values,
                        },
                    );
                }
                if let Some(&register) = self.bindings.get(&callee.text)
                    && let Some(key) = self.function_bindings.get(&register).cloned()
                {
                    let (function, result, parameters) = {
                        let dispatcher = self
                            .dispatches
                            .and_then(|table| table.dispatcher(&key))
                            .ok_or("missing function dispatcher")?;
                        (
                            dispatcher.index,
                            dispatcher.result,
                            dispatcher.parameters.clone(),
                        )
                    };
                    if arguments.len() != parameters.len() {
                        return Err("indirect call arity mismatch".into());
                    }
                    let mut values = Vec::with_capacity(arguments.len() + 1);
                    values.push(register);
                    for (index, argument) in arguments.iter().enumerate() {
                        if matches!(argument.kind, ExprKind::Argument { .. }) {
                            return Err("named arguments require a direct function call".into());
                        }
                        let reg = self.expression(argument)?;
                        values.push(self.coerce_value(reg, parameters[index])?);
                    }
                    return self.push(
                        result,
                        Operation::Call {
                            function,
                            arguments: values,
                        },
                    );
                }
                if let Some((function, result, param_types)) =
                    self.functions.get(callee.text.as_str()).cloned()
                {
                    let mut values = vec![None; param_types.len()];
                    for (index, argument) in arguments.iter().enumerate() {
                        let (slot, argument) = match &argument.kind {
                            ExprKind::Argument { slot, value, .. } => (*slot, value.as_ref()),
                            _ => (index, argument),
                        };
                        let expected_ty =
                            *param_types.get(slot).ok_or("invalid argument position")?;
                        let reg = self.expression(argument)?;
                        values[slot] = Some(self.coerce_value(reg, expected_ty)?);
                    }
                    return self.push(
                        result,
                        Operation::Call {
                            function,
                            arguments: values
                                .into_iter()
                                .collect::<Option<Vec<_>>>()
                                .ok_or("missing argument")?,
                        },
                    );
                }
                match callee.text.as_str() {
                    "gc" => self.push(ValueType::Unit, Operation::Collect),
                    "defer_reply" => self.push(ValueType::RequestId, Operation::DeferReply),
                    "fail" => {
                        if arguments.len() > 1 {
                            return Err("fail expects 0 or 1 arguments".into());
                        }
                        let message = if let Some(arg) = arguments.first() {
                            let reg = self.expression(arg)?;
                            self.retype_diverging(reg, ValueType::StringRef);
                            Some(reg)
                        } else {
                            None
                        };
                        let reg = self.push(ValueType::Unit, Operation::Fail(message))?;
                        self.diverging.insert(reg);
                        Ok(reg)
                    }
                    "hostcall" => {
                        if arguments.len() != 3 {
                            return Err("hostcall expects 3 arguments".into());
                        }
                        let capability = self.expression(&arguments[0])?;
                        let payload = self.expression(&arguments[1])?;
                        let timeout = self.expression(&arguments[2])?;
                        self.push(
                            ValueType::BytesRef,
                            Operation::Hostcall {
                                timeout,
                                arguments: vec![capability, payload],
                            },
                        )
                    }
                    _ => Err(format!("unsupported builtin call '{}'", callee.text)),
                }
            }
            ExprKind::Negate(value) => {
                let register = self.expression(value)?;
                let ty = if self.instructions[register].ty == ValueType::Float {
                    ValueType::Float
                } else {
                    self.retype_diverging(register, ValueType::Int);
                    ValueType::Int
                };
                self.push(ty, Operation::Negate(register))
            }
            ExprKind::Not(value) => {
                let register = self.expression(value)?;
                self.retype_diverging(register, ValueType::Bool);
                let zero = self.push(ValueType::Bool, Operation::Constant(0))?;
                self.push(
                    ValueType::Bool,
                    Operation::Compare(Comparison::Equal, register, zero),
                )
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                let expected_opt = self.resolve_branch_target_span(expression.span)?;
                let cond = self.expression(condition)?;
                let mut mutated = BTreeSet::new();
                collect_assigned_block(then_branch, &mut BTreeSet::new(), &mut mutated);
                if let Some(else_blk) = else_branch {
                    collect_assigned_block(else_blk, &mut BTreeSet::new(), &mut mutated);
                }
                let mutated_keys: Vec<String> = mutated
                    .into_iter()
                    .filter(|k| self.bindings.contains_key(k))
                    .collect();
                self.lower_branch_with(
                    cond,
                    &mutated_keys,
                    |this| {
                        let res = this.block(then_branch)?;
                        if let Some(target_ty) = expected_opt {
                            this.coerce_value(res, target_ty)
                        } else if else_branch.is_none() {
                            this.coerce_value(res, ValueType::Unit)
                        } else {
                            Ok(res)
                        }
                    },
                    |this| {
                        let res = match else_branch {
                            Some(else_blk) => this.block(else_blk)?,
                            None => this.push(ValueType::Unit, Operation::Constant(0))?,
                        };
                        if let Some(target_ty) = expected_opt {
                            this.coerce_value(res, target_ty)
                        } else {
                            Ok(res)
                        }
                    },
                )
            }
            ExprKind::IfLet {
                pattern,
                value,
                guards,
                then_branch,
                else_branch,
            } => self.lower_if_let_expr(
                pattern,
                value,
                guards,
                then_branch,
                else_branch,
                expression.span,
            ),
            ExprKind::Match { scrutinee, arms } => {
                let expected_opt = self.resolve_branch_target_span(expression.span)?;
                let scrut = self.expression(scrutinee)?;
                self.lower_match_arms(scrut, arms, expected_opt)
            }
            ExprKind::Propagate(value) => {
                let operand = self.expression(value)?;
                self.propagate(operand)
            }
            ExprKind::Return(value) => {
                let reply_ty = self
                    .return_reply_ty
                    .ok_or("return is only allowed inside a function or handler")?;
                let reply_reg = match value {
                    Some(expr) => {
                        let r = self.expression(expr)?;
                        self.coerce_value(r, reply_ty)?
                    }
                    None => self.push(ValueType::Unit, Operation::Constant(0))?,
                };
                self.normal_return(reply_reg)
            }
            ExprKind::Break(label) => self.break_loop(label.as_ref()),
            ExprKind::Continue(label) => {
                let (depth, values) = self.collect_loop_jump_values(label.as_ref())?;
                let reg = self.push(ValueType::Unit, Operation::Continue { depth, values })?;
                self.diverging.insert(reg);
                Ok(reg)
            }
            ExprKind::Binary {
                operator,
                left,
                right,
            } => {
                if *operator == BinaryOperator::Coalesce {
                    return self.lower_coalesce_expr(left, right, expression.span);
                }
                if matches!(operator, BinaryOperator::And | BinaryOperator::Or) {
                    let left_reg = self.expression(left)?;
                    let mut mutated = BTreeSet::new();
                    collect_assigned_expr(right, &BTreeSet::new(), &mut mutated);
                    let mutated_keys: Vec<String> = mutated
                        .into_iter()
                        .filter(|k| self.bindings.contains_key(k))
                        .collect();
                    if *operator == BinaryOperator::And {
                        return self.lower_branch_with(
                            left_reg,
                            &mutated_keys,
                            |this| this.expression(right),
                            |this| this.push(ValueType::Bool, Operation::Constant(0)),
                        );
                    } else {
                        return self.lower_branch_with(
                            left_reg,
                            &mutated_keys,
                            |this| this.push(ValueType::Bool, Operation::Constant(1)),
                            |this| this.expression(right),
                        );
                    }
                }
                let mut chain: Vec<(BinaryOperator, &Expr)> = Vec::new();
                let mut current = expression;
                while let ExprKind::Binary {
                    operator,
                    left,
                    right,
                } = &current.kind
                {
                    if matches!(
                        operator,
                        BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Coalesce
                    ) {
                        break;
                    }
                    chain.push((*operator, right));
                    current = left;
                }
                self.lower_chain(current, chain)
            }
            ExprKind::Argument { .. } | ExprKind::Error => {
                Err("cannot lower an invalid expression".into())
            }
        }
    }
}
