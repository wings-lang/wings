use super::pure_ops::pure_operation_valid;
use super::*;

impl Function {
    pub(super) fn validate(
        &self,
        state: ValueType,
        parameters: &[(String, ValueType)],
        reply: ValueType,
        allow_state: bool,
        allow_loops: bool,
    ) -> Result<(), String> {
        if self.instructions.len() > MAX_OPERATIONS {
            return Err("too many operations for the scalar prototype".into());
        }
        let mut types = Vec::new();
        let mut available = Vec::new();
        let mut branches = Vec::new();
        let mut expected_phis: std::collections::VecDeque<(usize, ValueType)> =
            std::collections::VecDeque::new();
        let mut seen_proc_gc_point = false;
        for instruction in &self.instructions {
            if let Some((expected_index, expected_ty)) = expected_phis.pop_front() {
                if !matches!(instruction.operation, Operation::PhiValue(actual) if actual == expected_index)
                    || instruction.ty != expected_ty
                {
                    return Err("invalid or missing phi result instruction".into());
                }
                types.push(instruction.ty);
                available.push(true);
                continue;
            }
            if matches!(instruction.operation, Operation::PhiValue(_)) {
                return Err("unexpected phi result instruction".into());
            }
            let operands = operands(&instruction.operation);
            if operands
                .into_iter()
                .any(|register| available.get(register) != Some(&true))
            {
                return Err(
                    "invalid scalar IR operand, type or forward reference, or branch scope".into(),
                );
            }
            let valid = match pure_operation_valid(
                &instruction.operation,
                instruction.ty,
                state,
                &types,
                allow_state,
                seen_proc_gc_point,
                parameters,
            ) {
                Some(valid) => valid,
                None => match instruction.operation {
                    Operation::SendSelf { ref arguments, .. } => {
                        matches!(instruction.ty, ValueType::Unit | ValueType::Int)
                            && arguments.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                    }
                    Operation::SendAfterSelf {
                        delay,
                        ref arguments,
                        ..
                    } => {
                        matches!(
                            instruction.ty,
                            ValueType::Unit | ValueType::Int | ValueType::RequestId
                        ) && types.get(delay) == Some(&ValueType::Int)
                            && arguments.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                    }
                    Operation::NullPid | Operation::SelfPid => instruction.ty == ValueType::Pid,
                    Operation::StopSelf => instruction.ty == ValueType::Unit,
                    Operation::SpawnSelf { ref arguments }
                    | Operation::SpawnActor { ref arguments, .. } => {
                        instruction.ty == ValueType::Pid
                            && arguments.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                    }
                    Operation::NullRequestId => instruction.ty == ValueType::RequestId,
                    Operation::IntToRequestId(value) => {
                        instruction.ty == ValueType::RequestId
                            && types.get(value) == Some(&ValueType::Int)
                    }
                    Operation::Monitor { target, .. } => {
                        matches!(instruction.ty, ValueType::Unit | ValueType::RequestId)
                            && types.get(target) == Some(&ValueType::Pid)
                    }
                    Operation::Hostcall {
                        timeout,
                        ref arguments,
                    } => {
                        instruction.ty == ValueType::BytesRef
                            && types.get(timeout) == Some(&ValueType::Int)
                            && arguments.len() == 2
                            && types.get(arguments[0]) == Some(&ValueType::StringRef)
                            && types.get(arguments[1]) == Some(&ValueType::BytesRef)
                    }
                    Operation::AsyncHostcall {
                        timeout,
                        ref arguments,
                        ref context,
                        ..
                    } => {
                        instruction.ty == ValueType::RequestId
                            && types.get(timeout) == Some(&ValueType::Int)
                            && arguments.len() == 2
                            && arguments.len() + context.len() <= MAX_PARAMETERS
                            && types.get(arguments[0]) == Some(&ValueType::StringRef)
                            && types.get(arguments[1]) == Some(&ValueType::BytesRef)
                            && context.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| wings_abi::is_supported_context_type(*ty))
                            })
                    }
                    Operation::Request {
                        target,
                        timeout,
                        ref arguments,
                        ref context,
                        ..
                    }
                    | Operation::RequestActor {
                        target,
                        timeout,
                        ref arguments,
                        ref context,
                        ..
                    } => {
                        matches!(instruction.ty, ValueType::RequestId | ValueType::Int)
                            && types.get(target) == Some(&ValueType::Pid)
                            && types.get(timeout) == Some(&ValueType::Int)
                            && arguments.len() + context.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                            && context.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| wings_abi::is_supported_context_type(*ty))
                            })
                    }
                    Operation::CancelRequest(value) => {
                        instruction.ty == ValueType::Unit
                            && types.get(value) == Some(&ValueType::RequestId)
                    }
                    Operation::CancelTimer(value) | Operation::Demonitor(value) => {
                        instruction.ty == ValueType::Bool
                            && types.get(value) == Some(&ValueType::RequestId)
                    }
                    Operation::DeferReply => instruction.ty == ValueType::RequestId,
                    Operation::CompleteReply { handle, value } => {
                        instruction.ty == ValueType::Bool
                            && types.get(handle) == Some(&ValueType::RequestId)
                            && types.get(value).is_some_and(|ty| ty.is_supported_reply())
                    }
                    Operation::SuperviseSpawn { ref arguments, .. } => {
                        instruction.ty == ValueType::Unit
                            && arguments.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                    }
                    Operation::SuperviseChildPid { .. } => instruction.ty == ValueType::Pid,
                    Operation::SuperviseStartDynamic { ref arguments, .. } => {
                        instruction.ty == ValueType::Pid
                            && arguments.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                    }
                    Operation::SuperviseStopDynamic { child } => {
                        instruction.ty == ValueType::Bool
                            && types.get(child) == Some(&ValueType::Pid)
                    }
                    Operation::SuperviseDynamicCount => instruction.ty == ValueType::Int,
                    Operation::Call { ref arguments, .. } => arguments.len() <= MAX_PARAMETERS,
                    Operation::Send {
                        target,
                        ref arguments,
                        ..
                    }
                    | Operation::SendActor {
                        target,
                        ref arguments,
                        ..
                    } => {
                        matches!(instruction.ty, ValueType::Unit | ValueType::Int)
                            && types.get(target) == Some(&ValueType::Pid)
                            && arguments.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                    }
                    Operation::SendAfter {
                        target,
                        delay,
                        ref arguments,
                        ..
                    }
                    | Operation::SendAfterActor {
                        target,
                        delay,
                        ref arguments,
                        ..
                    } => {
                        matches!(
                            instruction.ty,
                            ValueType::Unit | ValueType::Int | ValueType::RequestId
                        ) && types.get(target) == Some(&ValueType::Pid)
                            && types.get(delay) == Some(&ValueType::Int)
                            && arguments.len() <= MAX_PARAMETERS
                            && arguments.iter().all(|register| {
                                types
                                    .get(*register)
                                    .is_some_and(|ty| is_message_arg_type(*ty))
                            })
                    }
                    Operation::If(condition) => {
                        if branches.len() == 64 {
                            return Err("conditional nesting exceeds 64 branches".into());
                        }
                        branches.push(Region::Branch(types.len(), None));
                        instruction.ty == ValueType::Unit
                            && types.get(condition) == Some(&ValueType::Bool)
                    }
                    Operation::Else(ref values) => {
                        let Some(Region::Branch(start, arm)) = branches.last_mut() else {
                            return Err("else without matching if".into());
                        };
                        if arm.is_some() {
                            return Err("duplicate else in conditional".into());
                        }
                        if values.is_empty() || values.len() > MAX_PARAMETERS {
                            return Err("invalid branch arity".into());
                        }
                        let then_types: Vec<ValueType> =
                            values.iter().map(|&reg| types[reg]).collect();
                        *arm = Some(then_types);
                        available[start.saturating_add(1)..].fill(false);
                        instruction.ty == ValueType::Unit
                    }
                    Operation::EndIf(ref values) => {
                        let Some(Region::Branch(start, Some(then_types))) = branches.pop() else {
                            return Err("end-if without matching if/else".into());
                        };
                        available[start.saturating_add(1)..].fill(false);
                        let valid = values.len() == then_types.len()
                            && instruction.ty == then_types[0]
                            && values
                                .iter()
                                .zip(&then_types)
                                .all(|(&reg, &ty)| types.get(reg) == Some(&ty));
                        for (idx, &ty) in then_types.iter().enumerate().skip(1) {
                            expected_phis.push_back((idx, ty));
                        }
                        valid
                    }
                    Operation::Loop(ref initials) => {
                        if branches.len() == 64 {
                            return Err("control nesting exceeds 64 regions".into());
                        }
                        if !allow_loops || initials.is_empty() || initials.len() > MAX_PARAMETERS {
                            false
                        } else {
                            let phi_types: Vec<ValueType> =
                                initials.iter().map(|&reg| types[reg]).collect();
                            let valid = instruction.ty == phi_types[0];
                            for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
                                expected_phis.push_back((idx, ty));
                            }
                            branches.push(Region::Loop(types.len(), phi_types, false));
                            valid
                        }
                    }
                    Operation::While(condition, ref exit_values) => {
                        let Some(Region::Loop(_, phi_types, tested)) = branches.last_mut() else {
                            return Err("while without matching loop".into());
                        };
                        if *tested {
                            return Err("duplicate while in loop".into());
                        }
                        *tested = true;
                        instruction.ty == ValueType::Unit
                            && types.get(condition) == Some(&ValueType::Bool)
                            && exit_values.len() == phi_types.len()
                            && exit_values
                                .iter()
                                .zip(phi_types.iter())
                                .all(|(&reg, &ty)| types.get(reg) == Some(&ty))
                    }
                    Operation::EndLoop(ref values) => {
                        let Some(Region::Loop(start, phi_types, true)) = branches.pop() else {
                            return Err("end-loop without matching loop/while".into());
                        };
                        available[start..].fill(false);
                        let valid = values.len() == phi_types.len()
                            && instruction.ty == phi_types[0]
                            && values
                                .iter()
                                .zip(&phi_types)
                                .all(|(&reg, &ty)| types.get(reg) == Some(&ty));
                        for (idx, &ty) in phi_types.iter().enumerate().skip(1) {
                            expected_phis.push_back((idx, ty));
                        }
                        valid
                    }
                    Operation::Break { depth, ref values }
                    | Operation::Continue { depth, ref values } => {
                        let Some(Region::Loop(_, phi_types, true)) = branches
                            .iter()
                            .rev()
                            .filter(|r| matches!(r, Region::Loop(..)))
                            .nth(depth)
                        else {
                            return Err("break/continue outside loop body".into());
                        };
                        values.len() == phi_types.len()
                            && values
                                .iter()
                                .zip(phi_types.iter())
                                .all(|(&reg, &ty)| types.get(reg) == Some(&ty))
                    }
                    Operation::Return {
                        state: ret_state,
                        reply: ret_reply,
                    } => {
                        types.get(ret_state) == Some(&state) && types.get(ret_reply) == Some(&reply)
                    }
                    Operation::PhiValue(_) => false,
                    _ => unreachable!("pure operations are validated before this match"),
                },
            };
            if !valid {
                return Err("invalid scalar IR operand, type or forward reference".into());
            }
            if !allow_state
                && !matches!(
                    instruction.operation,
                    Operation::Constant(_)
                        | Operation::NullPid
                        | Operation::Argument(_)
                        | Operation::Negate(_)
                        | Operation::Binary(_, _, _)
                        | Operation::Compare(_, _, _)
                        | Operation::PhiValue(_)
                        | Operation::RecordField { .. }
                        | Operation::HeadInt(_)
                        | Operation::ListCursor(..)
                        | Operation::TailInts(_)
                        | Operation::HeadRef(_)
                        | Operation::TailRefs(_)
                        | Operation::IsEmptyInts(_)
                        | Operation::BytesLen(_)
                        | Operation::MapLen(_)
                        | Operation::StringLen(_)
                        | Operation::ByteAt(_, _)
                        | Operation::ReadI64Be(_, _)
                )
            {
                seen_proc_gc_point = true;
            }
            types.push(instruction.ty);
            available.push(!matches!(
                instruction.operation,
                Operation::If(_) | Operation::Else(_) | Operation::While(_, _)
            ));
        }
        if !expected_phis.is_empty() {
            return Err("missing phi result instruction".into());
        }
        if !branches.is_empty() {
            return Err("unterminated conditional in scalar IR".into());
        }
        if types.get(self.state) != Some(&state)
            || types.get(self.reply) != Some(&reply)
            || available.get(self.state) != Some(&true)
            || available.get(self.reply) != Some(&true)
        {
            return Err("invalid scalar IR state or reply register".into());
        }
        if self.root_plan().capacity > MAX_SHADOW_ROOTS {
            return Err("function exceeds 64 simultaneously live reference roots".into());
        }
        Ok(())
    }

    pub fn root_plan(&self) -> RootPlan {
        root_plan::build(self)
    }
}

fn is_message_arg_type(ty: ValueType) -> bool {
    matches!(
        ty,
        ValueType::Int
            | ValueType::Float
            | ValueType::Bool
            | ValueType::Unit
            | ValueType::ListRef
            | ValueType::TypedListRef(_)
            | ValueType::MapRef(_)
            | ValueType::BytesRef
            | ValueType::StringRef
            | ValueType::JsonRef
            | ValueType::Pid
    )
}
