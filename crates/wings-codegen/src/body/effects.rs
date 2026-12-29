use super::*;
use crate::emit::{fail_if_to, flush_budget, reload_budget};
use wings_ir::{ActorTarget, PidTarget, SendTarget};

pub(super) fn emit_effect_op(
    builder: &mut FunctionBuilder<'_>,
    emitter: &BodyEmitter<'_>,
    operation_ir: &Operation,
    result_ty: wings_abi::ValueType,
) -> Result<Value, String> {
    if matches!(operation_ir, Operation::SelfPid) {
        let fast_pid = builder.ins().load(
            types::I64,
            MemFlags::new(),
            emitter.env.context_ptr,
            std::mem::offset_of!(ScalarContext, self_pid) as i32,
        );
        let control_word = builder
            .ins()
            .load_atomic(types::I32, emitter.env.control_ptr, 0);
        let cancelled = builder
            .ins()
            .band_imm(control_word, i64::from(wings_abi::CONTROL_CANCELLED));
        let not_cancelled = builder.ins().icmp_imm(IntCC::Equal, cancelled, 0);
        let has_pid = builder.ins().icmp_imm(IntCC::NotEqual, fast_pid, 0);
        let fast_ok = builder.ins().band(has_pid, not_cancelled);
        let slow_block = builder.create_block();
        builder.set_cold_block(slow_block);
        let done_block = builder.create_block();
        builder.append_block_param(done_block, types::I64);
        builder
            .ins()
            .brif(fast_ok, done_block, &[fast_pid], slow_block, &[]);
        builder.switch_to_block(slow_block);
        let slow_val = emit_effect_call(builder, emitter, operation_ir, result_ty)?;
        builder.ins().jump(done_block, &[slow_val]);
        builder.switch_to_block(done_block);
        return Ok(builder.block_params(done_block)[0]);
    }
    emit_effect_call(builder, emitter, operation_ir, result_ty)
}

fn emit_effect_call(
    builder: &mut FunctionBuilder<'_>,
    emitter: &BodyEmitter<'_>,
    operation_ir: &Operation,
    result_ty: wings_abi::ValueType,
) -> Result<Value, String> {
    let pointer_type = emitter.env.pointer_type;
    let context_ptr = emitter.env.context_ptr;
    let budget = emitter.env.budget;
    let effect_signature = emitter.env.effect_signature;
    let exit = emitter.env.exit;
    let effect_arguments = emitter.effect_arguments;
    let function = &emitter.prepared.function;
    let registers = &emitter.registers;
    let (mut operation, handler, arguments, context_args): (_, _, &[usize], &[usize]) =
        match operation_ir {
            Operation::Send {
                target,
                handler,
                arguments,
            } => match target {
                SendTarget::SelfActor => (wings_abi::EFFECT_SEND_SELF, *handler, arguments, &[]),
                SendTarget::Pid(PidTarget::Local(_)) => {
                    (wings_abi::EFFECT_SEND, *handler, arguments, &[])
                }
                SendTarget::Pid(PidTarget::External { actor, .. }) => (
                    wings_abi::EFFECT_SEND_ACTOR,
                    wings_abi::encode_actor_handler(*actor, *handler)? as usize,
                    arguments,
                    &[],
                ),
            },
            Operation::SendAfter {
                target,
                handler,
                arguments,
                ..
            } => match target {
                SendTarget::SelfActor => {
                    (wings_abi::EFFECT_SEND_AFTER_SELF, *handler, arguments, &[])
                }
                SendTarget::Pid(PidTarget::Local(_)) => {
                    (wings_abi::EFFECT_SEND_AFTER, *handler, arguments, &[])
                }
                SendTarget::Pid(PidTarget::External { actor, .. }) => (
                    wings_abi::EFFECT_SEND_AFTER_ACTOR,
                    wings_abi::encode_actor_handler(*actor, *handler)? as usize,
                    arguments,
                    &[],
                ),
            },
            Operation::Monitor { handler, .. } => (wings_abi::EFFECT_MONITOR, *handler, &[], &[]),
            Operation::Hostcall { arguments, .. } => {
                (wings_abi::EFFECT_HOSTCALL, 0, arguments, &[])
            }
            Operation::AsyncHostcall {
                arguments, context, ..
            } => (wings_abi::EFFECT_ASYNC_HOSTCALL, 0, arguments, context),
            Operation::SelfPid => (wings_abi::EFFECT_SELF_PID, 0, &[], &[]),
            Operation::StopSelf => (wings_abi::EFFECT_STOP_SELF, 0, &[], &[]),
            Operation::Spawn { target, arguments } => match target {
                ActorTarget::Local => (wings_abi::EFFECT_SPAWN_SELF, 0, arguments, &[]),
                ActorTarget::External(actor) => {
                    (wings_abi::EFFECT_SPAWN_ACTOR, *actor, arguments, &[])
                }
            },
            Operation::Request {
                target,
                handler,
                arguments,
                context,
                ..
            } => match target {
                PidTarget::Local(_) => (wings_abi::EFFECT_REQUEST, *handler, arguments, context),
                PidTarget::External { actor, .. } => (
                    wings_abi::EFFECT_REQUEST_ACTOR,
                    wings_abi::encode_actor_handler(*actor, *handler)? as usize,
                    arguments,
                    context,
                ),
            },
            Operation::CancelRequest(_) => (wings_abi::EFFECT_CANCEL_REQUEST, 0, &[], &[]),
            Operation::CancelTimer(_) => (wings_abi::EFFECT_CANCEL_TIMER, 0, &[], &[]),
            Operation::Demonitor(_) => (wings_abi::EFFECT_DEMONITOR, 0, &[], &[]),
            Operation::DeferReply => (wings_abi::EFFECT_DEFER_REPLY, 0, &[], &[]),
            Operation::CompleteReply { value, .. } => {
                let handler = match function.instructions[*value].ty {
                    wings_abi::ValueType::RecordRef(schema) => {
                        wings_abi::encode_complete_reply_record(schema) as usize
                    }
                    _ => 0,
                };
                (
                    wings_abi::EFFECT_COMPLETE_REPLY,
                    handler,
                    std::slice::from_ref(value),
                    &[],
                )
            }
            Operation::SuperviseSpawn {
                child,
                actor,
                arguments,
            } => (
                wings_abi::EFFECT_SUPERVISE_SPAWN,
                wings_abi::encode_actor_handler(*actor, *child)? as usize,
                arguments,
                &[],
            ),
            Operation::SuperviseChildPid { child } => {
                (wings_abi::EFFECT_SUPERVISE_CHILD_PID, *child, &[], &[])
            }
            Operation::SuperviseStartDynamic { actor, arguments } => (
                wings_abi::EFFECT_SUPERVISE_START_DYNAMIC,
                *actor,
                arguments,
                &[],
            ),
            Operation::SuperviseStopDynamic { .. } => {
                (wings_abi::EFFECT_SUPERVISE_STOP_DYNAMIC, 0, &[], &[])
            }
            Operation::SuperviseDynamicCount => {
                (wings_abi::EFFECT_SUPERVISE_DYNAMIC_COUNT, 0, &[], &[])
            }
            _ => unreachable!(),
        };
    if result_ty == wings_abi::ValueType::Int
        && matches!(
            operation,
            wings_abi::EFFECT_SEND_SELF
                | wings_abi::EFFECT_SEND
                | wings_abi::EFFECT_SEND_ACTOR
                | wings_abi::EFFECT_SEND_AFTER_SELF
                | wings_abi::EFFECT_SEND_AFTER
                | wings_abi::EFFECT_SEND_AFTER_ACTOR
                | wings_abi::EFFECT_REQUEST
                | wings_abi::EFFECT_REQUEST_ACTOR
        )
    {
        operation |= wings_abi::EFFECT_TRY_FLAG;
    }
    let total_args = arguments.len() + context_args.len();
    let request = effect_arguments.ok_or("missing effect argument storage")?;
    let list_mask = arguments
        .iter()
        .chain(context_args.iter())
        .enumerate()
        .fold(0u64, |mask, (index, register)| {
            mask | (u64::from(function.instructions[*register].ty.uses_list_payload()) << index)
        });
    let list_mask = builder.ins().iconst(types::I64, list_mask as i64);
    builder.ins().store(
        MemFlags::new(),
        list_mask,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, list_mask) as i32,
    );
    let bytes_mask = arguments
        .iter()
        .chain(context_args.iter())
        .enumerate()
        .fold(0u64, |mask, (index, register)| {
            mask | (u64::from(
                function.instructions[*register].ty == wings_abi::ValueType::BytesRef,
            ) << index)
        });
    let bytes_mask = builder.ins().iconst(types::I64, bytes_mask as i64);
    builder.ins().store(
        MemFlags::new(),
        bytes_mask,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, bytes_mask) as i32,
    );
    let string_mask = arguments
        .iter()
        .chain(context_args.iter())
        .enumerate()
        .fold(0u64, |mask, (index, register)| {
            mask | (u64::from(matches!(
                function.instructions[*register].ty,
                wings_abi::ValueType::StringRef | wings_abi::ValueType::JsonRef
            )) << index)
        });
    let string_mask = builder.ins().iconst(types::I64, string_mask as i64);
    builder.ins().store(
        MemFlags::new(),
        string_mask,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, string_mask) as i32,
    );
    let buffer = builder
        .ins()
        .iadd_imm(request, i64::from(EFFECT_ARGUMENT_OFFSET));
    let output = builder
        .ins()
        .iadd_imm(request, i64::from(EFFECT_RESULT_OFFSET));
    for (index, register) in arguments.iter().chain(context_args.iter()).enumerate() {
        builder.ins().store(
            MemFlags::new(),
            registers[*register],
            buffer,
            (index * 8) as i32,
        );
    }
    let callback = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context_ptr,
        std::mem::offset_of!(ScalarContext, effect_call) as i32,
    );
    let missing = builder.ins().icmp_imm(IntCC::Equal, callback, 0);
    fail_if_to(builder, missing, STATUS_INVALID_CONTROL, exit);
    let target = builder.ins().iconst(types::I32, handler as i64);
    let operation = builder.ins().iconst(types::I32, i64::from(operation));
    let pid = match operation_ir {
        Operation::Send {
            target: SendTarget::Pid(target),
            ..
        }
        | Operation::SendAfter {
            target: SendTarget::Pid(target),
            ..
        }
        | Operation::Request { target, .. } => registers[target.pid()],
        Operation::Monitor { target, .. }
        | Operation::CancelRequest(target)
        | Operation::CancelTimer(target)
        | Operation::Demonitor(target)
        | Operation::CompleteReply { handle: target, .. }
        | Operation::SuperviseStopDynamic { child: target } => registers[*target],
        _ => builder.ins().iconst(types::I64, 0),
    };
    let count = builder.ins().iconst(pointer_type, total_args as i64);
    let context_count = builder
        .ins()
        .iconst(pointer_type, context_args.len() as i64);
    let (completion, timeout) = match operation_ir {
        Operation::Request {
            callback, timeout, ..
        }
        | Operation::AsyncHostcall {
            callback, timeout, ..
        } => (*callback, registers[*timeout]),
        Operation::SendAfter { delay, .. } => (0, registers[*delay]),
        Operation::Hostcall { timeout, .. } => (0, registers[*timeout]),
        _ => (0, builder.ins().iconst(types::I64, 0)),
    };
    let completion = builder.ins().iconst(types::I32, completion as i64);
    builder.ins().store(
        MemFlags::new(),
        completion,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, callback) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        timeout,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, timeout_ms) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        operation,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, operation) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        target,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, handler) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        pid,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, target) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        buffer,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, arguments) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        count,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, count) as i32,
    );
    builder.ins().store(
        MemFlags::new(),
        context_count,
        request,
        std::mem::offset_of!(wings_abi::EffectRequest, context_count) as i32,
    );
    flush_budget(builder, context_ptr, budget);
    let call =
        builder
            .ins()
            .call_indirect(effect_signature, callback, &[context_ptr, request, output]);
    let status = builder.inst_results(call)[0];
    // Preserve effect-runtime charges on both continued and terminal paths.
    reload_budget(builder, context_ptr, budget);
    let failed = builder.ins().icmp_imm(IntCC::NotEqual, status, 0);
    let continued = builder.create_block();
    builder.ins().brif(failed, exit, &[status], continued, &[]);
    builder.switch_to_block(continued);
    Ok(builder.ins().load(types::I64, MemFlags::new(), output, 0))
}
