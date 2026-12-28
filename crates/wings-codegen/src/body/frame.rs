use super::*;
use crate::emit::{ShadowRoots, flush_budget};
use crate::llvm::{Context, FramePolicy};

pub(super) fn scalar_params(kind: BodyKind, parameters: &[Value]) -> ScalarParams<'_> {
    match kind {
        BodyKind::Procedure { .. } => ScalarParams::Procedure(parameters),
        BodyKind::Handler | BodyKind::LeafHandler | BodyKind::InlineLeafHandler { .. } => {
            ScalarParams::Handler {
                state: parameters[0],
                inline_args: [parameters[1], parameters[2], parameters[3]],
                args_ptr: parameters[4],
            }
        }
    }
}

/// Pushes the current managed frame id onto `ScalarContext::fault_stack`.
/// The stack is a ring buffer indexed by depth, so deep recursion retains the
/// innermost frames without bounds branches.
pub(super) fn emit_fault_push(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    frame: u32,
) {
    let stack_offset = std::mem::offset_of!(ScalarContext, fault_stack) as i32;
    let depth_offset = stack_offset + std::mem::offset_of!(wings_abi::FaultStack, depth) as i32;
    let frames_offset = stack_offset + std::mem::offset_of!(wings_abi::FaultStack, frames) as i32;
    let depth = builder
        .ins()
        .load(types::I32, MemFlags::new(), context_ptr, depth_offset);
    let next = builder.ins().iadd_imm(depth, 1);
    builder
        .ins()
        .store(MemFlags::new(), next, context_ptr, depth_offset);
    let mask = builder
        .ins()
        .iconst(types::I32, (wings_abi::MAX_FAULT_FRAMES - 1) as i64);
    let slot = builder.ins().band(depth, mask);
    let offset = builder.ins().uextend(pointer_type, slot);
    let offset = builder.ins().ishl_imm(offset, 2);
    let base = builder
        .ins()
        .iadd_imm(context_ptr, i64::from(frames_offset));
    let address = builder.ins().iadd(base, offset);
    let value = builder.ins().iconst(types::I32, i64::from(frame));
    builder.ins().store(MemFlags::new(), value, address, 0);
}

/// Enters the managed fault-stack frame for a body. For leaf bodies (no
/// managed `Call` instructions), returns `Some(frame)` so the frame id is only
/// written on the cold error-exit path and the hot success path performs zero
/// fault-stack memory traffic.
pub(super) fn enter_fault_frame(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    kind: BodyKind,
    function: &Function,
    frame: u32,
) -> Option<u32> {
    let defer = match kind {
        BodyKind::LeafHandler | BodyKind::InlineLeafHandler { .. } => true,
        BodyKind::Procedure { .. } => !function
            .instructions
            .iter()
            .any(|inst| matches!(inst.operation, Operation::Call { .. })),
        BodyKind::Handler => false,
    };
    if defer {
        Some(frame)
    } else {
        emit_fault_push(builder, pointer_type, context_ptr, frame);
        None
    }
}

/// Pops one successful managed frame. Error exits intentionally keep their
/// frames so the runtime can report the faulting call chain.
pub(super) fn emit_fault_pop(builder: &mut FunctionBuilder<'_>, context_ptr: Value) {
    let depth_offset = std::mem::offset_of!(ScalarContext, fault_stack) as i32
        + std::mem::offset_of!(wings_abi::FaultStack, depth) as i32;
    let depth = builder
        .ins()
        .load(types::I32, MemFlags::new(), context_ptr, depth_offset);
    let previous = builder.ins().iadd_imm(depth, -1);
    builder
        .ins()
        .store(MemFlags::new(), previous, context_ptr, depth_offset);
}

/// Emits the entry-wrapper stack probe checking that `stack_pointer - limit >= required`.
/// Branches to `fail_stack` on null limit, underflow, or insufficient margin; leaves the
/// builder positioned in the continuation block on success.
pub(crate) fn emit_entry_stack_check(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    required_bytes: u32,
    fail_stack: Block,
) {
    let limit = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context_ptr,
        std::mem::offset_of!(ScalarContext, stack_limit) as i32,
    );
    let check_below = builder.create_block();
    let missing = builder.ins().icmp_imm(IntCC::Equal, limit, 0);
    builder
        .ins()
        .brif(missing, fail_stack, &[], check_below, &[]);

    builder.switch_to_block(check_below);
    let stack_pointer = builder.ins().get_stack_pointer(pointer_type);
    let below_limit = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, stack_pointer, limit);
    let check_margin = builder.create_block();
    builder
        .ins()
        .brif(below_limit, fail_stack, &[], check_margin, &[]);

    builder.switch_to_block(check_margin);
    let available = builder.ins().isub(stack_pointer, limit);
    let insufficient = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        available,
        i64::from(required_bytes),
    );
    let run_body = builder.create_block();
    builder
        .ins()
        .brif(insufficient, fail_stack, &[], run_body, &[]);
    builder.switch_to_block(run_body);
}

pub(super) fn emit_inline_stack_probe(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    identifier: FuncId,
) {
    let limit = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context_ptr,
        std::mem::offset_of!(ScalarContext, stack_limit) as i32,
    );
    let missing = builder.ins().icmp_imm(IntCC::Equal, limit, 0);
    fail_if(builder, missing, STATUS_STACK_EXHAUSTED);
    let stack_pointer = builder.ins().get_stack_pointer(pointer_type);
    let below_limit = builder
        .ins()
        .icmp(IntCC::UnsignedLessThan, stack_pointer, limit);
    fail_if(builder, below_limit, STATUS_STACK_EXHAUSTED);
    let available = builder.ins().isub(stack_pointer, limit);
    let frame_bytes = identifier.frame_hint.unwrap_or(0);
    let insufficient = builder.ins().icmp_imm(
        IntCC::UnsignedLessThan,
        available,
        i64::from(frame_bytes + ENTRY_STACK_MARGIN),
    );
    fail_if(builder, insufficient, STATUS_STACK_EXHAUSTED);
}

pub(super) fn import_runtime_signatures(
    module: &ObjectModule,
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
) -> (SigRef, SigRef, SigRef) {
    let mut slow_signature = module.make_signature();
    slow_signature.params.push(AbiParam::new(pointer_type));
    slow_signature.returns.push(AbiParam::new(types::I32));
    let mut heap_signature = module.make_signature();
    heap_signature.params = vec![
        AbiParam::new(pointer_type),
        AbiParam::new(types::I32),
        AbiParam::new(types::I64),
        AbiParam::new(pointer_type),
    ];
    heap_signature.returns.push(AbiParam::new(types::I32));
    let mut effect_signature = module.make_signature();
    effect_signature.params = vec![
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
        AbiParam::new(pointer_type),
    ];
    effect_signature.returns.push(AbiParam::new(types::I32));
    (
        builder.import_signature(slow_signature),
        builder.import_signature(heap_signature),
        builder.import_signature(effect_signature),
    )
}

pub(crate) fn is_heap_op(operation: &Operation) -> bool {
    if let Operation::Stdlib { function, .. } = operation {
        return !crate::emit::is_pure_scalar_stdlib(*function);
    }
    matches!(
        operation,
        Operation::RecordNew { .. }
            | Operation::RecordField { .. }
            | Operation::Collect
            | Operation::Fail(Some(_))
            | Operation::EmptyInts
            | Operation::PrependInt(_, _)
            | Operation::HeadInt(_)
            | Operation::ListCursor(..)
            | Operation::TailInts(_)
            | Operation::PrependRef(_, _)
            | Operation::HeadRef(_)
            | Operation::TailRefs(_)
            | Operation::IsEmptyInts(_)
            | Operation::FillBytes(_, _)
            | Operation::BytesLen(_)
            | Operation::ByteAt(_, _)
            | Operation::ReplaceByte(_)
            | Operation::ReadI64Be(_, _)
            | Operation::ReplaceI64Be(_)
            | Operation::BytesSlice(_)
            | Operation::ConcatBytes(_, _)
            | Operation::MapEmpty(_)
            | Operation::MapLen(_)
            | Operation::MapContains(_, _)
            | Operation::MapGet(_, _)
            | Operation::MapSet(_)
            | Operation::MapRemove(_, _)
            | Operation::MapKeyAt(_, _)
            | Operation::MapValAt(_, _)
            | Operation::StringFromBytes(_)
            | Operation::StringBytes(_)
            | Operation::StringLen(_)
            | Operation::StringAt(_, _)
            | Operation::StringSlice(_)
            | Operation::ConcatStrings(_, _)
            | Operation::EqualStrings(_, _)
            | Operation::StringLiteral(_)
            | Operation::FormatString { .. }
            | Operation::PackBytes { .. }
            | Operation::PackObject(_)
            | Operation::JsonExtend(_)
            | Operation::BytesLiteral(_)
            | Operation::IntToString(_)
            | Operation::FloatToString(_)
            | Operation::BoolToString(_)
            | Operation::JsonParse { .. }
            | Operation::JsonNull
            | Operation::JsonBool(_)
            | Operation::JsonInt(_)
            | Operation::JsonFloat(_)
            | Operation::JsonStr(_)
            | Operation::JsonArray(_)
            | Operation::JsonObject
            | Operation::JsonRender(_)
            | Operation::JsonGet { .. }
            | Operation::JsonAt { .. }
            | Operation::JsonAsStr { .. }
            | Operation::JsonAsInt { .. }
            | Operation::JsonAsFloat { .. }
            | Operation::JsonAsBool { .. }
            | Operation::JsonLen(_)
            | Operation::JsonKind(_)
            | Operation::JsonSet(_)
            | Operation::JsonPush(_, _)
            | Operation::JsonItem(_, _)
            | Operation::JsonKeys(_)
    )
}

pub(super) fn setup_shadow_roots(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    context_ptr: Value,
    capacity: usize,
) -> Option<ShadowRoots> {
    if capacity != 0 {
        let slot = builder.create_sized_stack_slot(StackSlotData::new(
            (std::mem::size_of::<ShadowFrame>() + capacity * 8) as u32,
            3,
        ));
        let frame = builder.ins().stack_addr(pointer_type, slot, 0);
        let slots = builder.ins().stack_addr(
            pointer_type,
            slot,
            std::mem::size_of::<ShadowFrame>() as i32,
        );
        let previous = builder.declare_var(pointer_type);
        let linked = builder.declare_var(types::I8);
        let zero_ptr = builder.ins().iconst(pointer_type, 0);
        let zero_i8 = builder.ins().iconst(types::I8, 0);
        builder.def_var(previous, zero_ptr);
        builder.def_var(linked, zero_i8);
        Some(ShadowRoots {
            context_ptr,
            frame,
            slots,
            previous,
            linked,
        })
    } else {
        None
    }
}

pub(super) fn unlink_shadow_roots(builder: &mut FunctionBuilder<'_>, roots: Option<ShadowRoots>) {
    let Some(roots) = roots else {
        return;
    };
    let is_linked = builder.use_var(roots.linked);
    let do_unlink = builder.create_block();
    builder.set_cold_block(do_unlink);
    let after_unlink = builder.create_block();
    builder
        .ins()
        .brif(is_linked, do_unlink, &[], after_unlink, &[]);
    builder.switch_to_block(do_unlink);
    let prev = builder.use_var(roots.previous);
    builder.ins().store(
        MemFlags::new(),
        prev,
        roots.context_ptr,
        std::mem::offset_of!(ScalarContext, roots) as i32,
    );
    builder.ins().jump(after_unlink, &[]);
    builder.switch_to_block(after_unlink);
}

fn heap_scratch_bytes(function: &Function, elided: &[bool]) -> u32 {
    if function.instructions.iter().any(|instruction| {
        matches!(
            instruction.operation,
            Operation::FormatString { .. }
                | Operation::PackBytes { .. }
                | Operation::PackObject(_)
                | Operation::JsonExtend(_)
        )
    }) {
        return 272;
    }
    match function
        .instructions
        .iter()
        .enumerate()
        .filter(|(index, _)| !elided[*index])
        .filter_map(|(_, instruction)| match &instruction.operation {
            Operation::RecordNew { arguments, .. } => Some(arguments.len()),
            _ => None,
        })
        .max()
    {
        Some(fields) => ((fields + 1) * 8).max(24) as u32,
        None => 24,
    }
}

fn effect_scratch_bytes(function: &Function) -> Option<u32> {
    let max_words = function
        .instructions
        .iter()
        .filter(|instruction| instruction.operation.is_effect())
        .map(|instruction| match &instruction.operation {
            Operation::SendSelf { arguments, .. }
            | Operation::SendAfterSelf { arguments, .. }
            | Operation::Send { arguments, .. }
            | Operation::SendActor { arguments, .. }
            | Operation::SendAfter { arguments, .. }
            | Operation::SendAfterActor { arguments, .. }
            | Operation::Hostcall { arguments, .. }
            | Operation::SpawnSelf { arguments }
            | Operation::SpawnActor { arguments, .. }
            | Operation::SuperviseSpawn { arguments, .. }
            | Operation::SuperviseStartDynamic { arguments, .. } => arguments.len(),
            Operation::Request {
                arguments, context, ..
            }
            | Operation::RequestActor {
                arguments, context, ..
            }
            | Operation::AsyncHostcall {
                arguments, context, ..
            } => arguments.len() + context.len(),
            Operation::CompleteReply { .. } => 1,
            _ => 0,
        })
        .max()?;
    Some((max_words.max(1) * 8) as u32 + EFFECT_ARGUMENT_OFFSET as u32)
}

pub(super) fn setup_call_scratches(
    builder: &mut FunctionBuilder<'_>,
    pointer_type: types::Type,
    function: &Function,
    elided: &[bool],
    uses_heap: bool,
) -> (Option<Value>, Option<Value>) {
    let heap_output = uses_heap.then(|| {
        let scratch_bytes = heap_scratch_bytes(function, elided);
        let slot = builder.create_sized_stack_slot(StackSlotData::new(scratch_bytes, 3));
        builder.ins().stack_addr(pointer_type, slot, 0)
    });
    let effect_arguments = effect_scratch_bytes(function).map(|scratch_bytes| {
        let slot = builder.create_sized_stack_slot(StackSlotData::new(scratch_bytes, 3));
        builder.ins().stack_addr(pointer_type, slot, 0)
    });
    (heap_output, effect_arguments)
}

pub(super) fn emit_epilogue(mut builder: FunctionBuilder<'_>, emitter: &BodyEmitter<'_>) {
    let pointer_type = emitter.env.pointer_type;
    let context_ptr = emitter.env.context_ptr;
    let budget = emitter.env.budget;
    let roots = emitter.env.roots;
    let exit = emitter.env.exit;
    let function = &emitter.prepared.function;
    let registers = &emitter.registers;
    let block_terminated = emitter.block_terminated;
    let deferred_fault_frame = emitter.deferred_fault_frame;
    match emitter.kind {
        BodyKind::Handler | BodyKind::LeafHandler | BodyKind::InlineLeafHandler { .. } => {
            if !block_terminated {
                let output_offset = std::mem::offset_of!(ScalarContext, output) as i32;
                builder.ins().store(
                    MemFlags::new(),
                    registers[function.state],
                    context_ptr,
                    output_offset,
                );
                builder.ins().store(
                    MemFlags::new(),
                    registers[function.reply],
                    context_ptr,
                    output_offset + 8,
                );
                let status = builder.ins().iconst(types::I32, 0);
                builder.ins().jump(exit, &[status]);
            }
            builder.switch_to_block(exit);
            let status = builder.block_params(exit)[0];
            if let Some(frame) = deferred_fault_frame {
                let record = builder.create_block();
                let finish = builder.create_block();
                builder.set_cold_block(record);
                let is_ok = builder.ins().icmp_imm(IntCC::Equal, status, 0);
                builder.ins().brif(is_ok, finish, &[], record, &[]);
                builder.switch_to_block(record);
                emit_fault_push(&mut builder, pointer_type, context_ptr, frame);
                builder.ins().jump(finish, &[]);
                builder.switch_to_block(finish);
            }
            flush_budget(&mut builder, context_ptr, budget);
            unlink_shadow_roots(&mut builder, roots);
            builder.ins().return_(&[status]);
        }
        BodyKind::Procedure { .. } => {
            if !block_terminated {
                flush_budget(&mut builder, context_ptr, budget);
                unlink_shadow_roots(&mut builder, roots);
                if deferred_fault_frame.is_none() {
                    emit_fault_pop(&mut builder, context_ptr);
                }
                let ok = builder.ins().iconst(types::I32, 0);
                builder.ins().return_(&[ok, registers[function.reply]]);
            }
            builder.switch_to_block(exit);
            let status = builder.block_params(exit)[0];
            if let Some(frame) = deferred_fault_frame {
                emit_fault_push(&mut builder, pointer_type, context_ptr, frame);
            }
            flush_budget(&mut builder, context_ptr, budget);
            unlink_shadow_roots(&mut builder, roots);
            let zero = builder.ins().iconst(types::I64, 0);
            builder.ins().return_(&[status, zero]);
        }
    }
    builder.seal_all_blocks();
    builder.finalize();
}

pub(super) fn finalize_function(
    module: &mut ObjectModule,
    identifier: FuncId,
    context: &mut Context,
    name: &str,
    max_frame_bytes: u32,
) -> Result<(FuncId, u32), String> {
    module
        .define_function(identifier, context)
        .map_err(|error| error.to_string())?;
    module.require_frame(identifier, name, max_frame_bytes, FramePolicy::Reject);
    module.clear_context(context);
    Ok((identifier, identifier.frame_hint.unwrap_or(0)))
}

/// Compiles `context` and defines `identifier` only when its stack frame fits
/// within `max_frame_bytes`. Returns `Ok(None)` without defining `identifier`
/// when the frame exceeds the inline margin so the caller can fall back to the
/// trampoline + `LeafHandler` path.
pub(super) fn try_finalize_inline_function(
    module: &mut ObjectModule,
    identifier: FuncId,
    context: &mut Context,
    max_frame_bytes: u32,
) -> Result<Option<(FuncId, u32)>, String> {
    if identifier
        .frame_hint
        .is_some_and(|frame_bytes| frame_bytes > max_frame_bytes)
    {
        unsafe { llvm_sys::core::LLVMDeleteFunction(identifier.function) };
        module.clear_context(context);
        return Ok(None);
    }
    module.define_function(identifier, context)?;
    module.require_frame(
        identifier,
        "inline leaf handler",
        max_frame_bytes,
        FramePolicy::InlineCandidate,
    );
    module.clear_context(context);
    Ok(Some((identifier, identifier.frame_hint.unwrap_or(0))))
}

pub(super) fn declare_body(
    module: &mut ObjectModule,
    name: &str,
    kind: BodyKind,
    signature: &crate::llvm::Signature,
) -> Result<FuncId, String> {
    match kind {
        BodyKind::InlineLeafHandler {
            declared_id: Some(id),
            ..
        } => return Ok(id),
        BodyKind::InlineLeafHandler { linkage, .. } => {
            module.declare_function(name, linkage, signature)
        }
        _ => module.declare_function(&format!("{name}_body"), Linkage::Local, signature),
    }
    .map_err(|error| error.to_string())
}

pub(super) fn configure_body_signature(
    signature: &mut crate::llvm::Signature,
    kind: BodyKind,
    pointer_type: types::Type,
) {
    signature.managed_context = true;
    match kind {
        BodyKind::Handler | BodyKind::LeafHandler | BodyKind::InlineLeafHandler { .. } => {
            signature.params = vec![
                AbiParam::new(types::I64),
                AbiParam::new(types::I64),
                AbiParam::new(types::I64),
                AbiParam::new(types::I64),
                AbiParam::new(pointer_type),
            ];
            signature.returns = vec![AbiParam::new(types::I32)];
        }
        BodyKind::Procedure { arity, .. } => {
            signature.params = vec![AbiParam::new(types::I64); arity];
            signature.returns = vec![AbiParam::new(types::I32), AbiParam::new(types::I64)];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wings_abi::ValueType;
    use wings_ir::Instruction;

    fn record_new_function(fields: usize) -> Function {
        Function {
            instructions: vec![Instruction {
                ty: ValueType::RecordRef(0),
                operation: Operation::RecordNew {
                    schema: 0,
                    arguments: vec![0; fields],
                },
                source: None,
            }],
            state: 0,
            reply: 0,
        }
    }

    #[test]
    fn heap_scratch_fits_schema_and_every_record_field() {
        let function = record_new_function(16);
        let elided = vec![false; function.instructions.len()];
        assert_eq!(heap_scratch_bytes(&function, &elided), 17 * 8);
        for fields in [0, 2, 9, 10, 16] {
            let function = record_new_function(fields);
            let elided = vec![false; function.instructions.len()];
            let bytes = heap_scratch_bytes(&function, &elided);
            assert!(bytes >= ((fields + 1) * 8) as u32, "fields={fields}");
            assert!(bytes >= 24, "fields={fields}");
        }
        let function = record_new_function(16);
        assert_eq!(heap_scratch_bytes(&function, &[true]), 24);
    }

    #[test]
    fn effect_scratch_sizes_to_largest_effect_payload() {
        let pure = record_new_function(2);
        assert_eq!(effect_scratch_bytes(&pure), None);

        let send_two = Function {
            instructions: vec![Instruction {
                ty: ValueType::Unit,
                operation: Operation::Send {
                    target: 0,
                    handler: 1,
                    arguments: vec![2, 3],
                },
                source: None,
            }],
            state: 0,
            reply: 0,
        };
        assert_eq!(
            effect_scratch_bytes(&send_two),
            Some((2 * 8) + EFFECT_ARGUMENT_OFFSET as u32)
        );

        let complete_reply = Function {
            instructions: vec![Instruction {
                ty: ValueType::Unit,
                operation: Operation::CompleteReply {
                    handle: 0,
                    value: 1,
                },
                source: None,
            }],
            state: 0,
            reply: 0,
        };
        assert_eq!(
            effect_scratch_bytes(&complete_reply),
            Some(8 + EFFECT_ARGUMENT_OFFSET as u32)
        );

        let request_with_ctx = Function {
            instructions: vec![Instruction {
                ty: ValueType::RequestId,
                operation: Operation::Request {
                    target: 0,
                    handler: 1,
                    callback: 2,
                    timeout: 3,
                    arguments: vec![4, 5],
                    context: vec![6, 7, 8],
                },
                source: None,
            }],
            state: 0,
            reply: 0,
        };
        assert_eq!(
            effect_scratch_bytes(&request_with_ctx),
            Some((5 * 8) + EFFECT_ARGUMENT_OFFSET as u32)
        );
    }
}
