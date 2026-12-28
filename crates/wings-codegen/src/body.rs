mod calls;
mod context;
mod control;
mod debug;
mod effects;
pub(super) mod frame;
mod literals;
mod superblock;

pub(super) use context::{BodyContext, BodyKind};

use super::*;
use crate::emit::{
    ScalarParams, emit_heap_op, emit_pure_scalar, init_budget, is_deferrable_op,
    is_inline_alloc_op, is_pure_scalar, needs_inline_roots, poll_control,
    publish_roots_incremental,
};

pub(super) fn compile_body(
    module: &mut ObjectModule,
    name: &str,
    prepared: &PreparedBody,
    kind: BodyKind,
    max_frame_bytes: u32,
    ctx: &mut BodyContext<'_>,
) -> Result<(FuncId, u32), String> {
    try_compile_inline_body(module, name, prepared, kind, max_frame_bytes, ctx)?
        .ok_or_else(|| format!("scalar stack frame for {name} exceeded limit {max_frame_bytes}"))
}

pub(super) fn try_compile_inline_body(
    module: &mut ObjectModule,
    name: &str,
    prepared: &PreparedBody,
    kind: BodyKind,
    max_frame_bytes: u32,
    ctx: &mut BodyContext<'_>,
) -> Result<Option<(FuncId, u32)>, String> {
    if matches!(kind, BodyKind::InlineLeafHandler { .. }) && module.inline_rejected(name) {
        return Ok(None);
    }
    let BodyContext {
        procedures,
        literal_pool,
        fault_frame,
    } = ctx;
    let fault_frame = *fault_frame;
    let PreparedBody {
        function,
        source_line,
        analysis,
        plan,
        reuse_donors,
        ..
    } = prepared;
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    frame::configure_body_signature(&mut context.func.signature, kind, pointer_type);
    let identifier = frame::declare_body(module, name, kind, &context.func.signature)?;
    debug::attach_scope(module, function, *source_line, identifier, name);
    let callees: Vec<_> = procedures
        .iter()
        .map(|identifier| module.declare_func_in_func(*identifier, &mut context.func))
        .collect();
    let literals = literals::declare_literals(module, &mut context.func, function, literal_pool)?;
    let mut builder_context = FunctionBuilderContext::new();
    context.func.identifier = Some(identifier);
    let mut builder = FunctionBuilder::new(&mut context.func, &mut builder_context);
    let (slow_signature, heap_signature, effect_signature) =
        frame::import_runtime_signatures(module, &mut builder, pointer_type);
    let entry = builder.create_block();
    builder.append_block_params_for_function_params(entry);
    builder.switch_to_block(entry);
    let mut parameters = builder.block_params(entry).to_vec();
    let context_ptr = builder.context_parameter(pointer_type);
    let deferred_fault_frame =
        frame::enter_fault_frame(&mut builder, pointer_type, context_ptr, kind, function, fault_frame);
    let visible_parameters = match kind {
        BodyKind::Procedure { arity, .. } => arity,
        _ => 5,
    };
    parameters.truncate(visible_parameters);
    if matches!(kind, BodyKind::InlineLeafHandler { .. }) {
        frame::emit_inline_stack_probe(&mut builder, pointer_type, context_ptr, identifier);
    }
    let control_ptr = builder.ins().load(
        pointer_type,
        MemFlags::new(),
        context_ptr,
        std::mem::offset_of!(ScalarContext, control) as i32,
    );
    let budget = init_budget(&mut builder, context_ptr);
    let exit = builder.create_block();
    builder.append_block_param(exit, types::I32);
    let roots = frame::setup_shadow_roots(&mut builder, pointer_type, context_ptr, plan.capacity);
    let (heap_output, effect_arguments) = frame::setup_call_scratches(
        &mut builder,
        pointer_type,
        function,
        &analysis.elided,
        prepared.uses_heap,
    );
    let register_types: Vec<wings_abi::ValueType> =
        function.instructions.iter().map(|i| i.ty).collect();
    let mut registers = Vec::new();
    let mut payloads = std::collections::BTreeMap::new();
    let mut branches: Vec<(Block, Block, bool, bool)> = Vec::new();
    let mut loops: Vec<control::LoopState> = Vec::new();
    let mut checked_slots = crate::emit::heap::CheckedSlotCache::default();
    let mut prepaid_until = 0;
    let mut block_terminated = false;
    // Straight-line ops fold their step charge into the next poll (capped).
    const DEFER_POLL_MAX: usize = 16;
    let mut deferred_steps = 0usize;
    let mut published_roots: Option<&[usize]> = Some(&[]);
    let mut index = 0;
    let mut tail_polled = false;
    let self_loop_header = calls::setup_procedure_entry(
        &mut builder,
        function,
        kind,
        &mut parameters,
        &mut registers,
        &mut published_roots,
        &mut deferred_steps,
        &mut index,
    );
    while index < function.instructions.len() {
        if !block_terminated
            && index >= prepaid_until
            && let Some(sb) = superblock::try_emit_superblock(
                module,
                &mut builder,
                pointer_type,
                context_ptr,
                control_ptr,
                budget,
                slow_signature,
                exit,
                roots,
                function,
                &register_types,
                kind,
                &parameters,
                analysis,
                plan,
                &loops,
                &mut registers,
                &mut published_roots,
                &mut deferred_steps,
                index,
            )
        {
            index = sb.next_index;
            prepaid_until = prepaid_until.max(sb.prepaid_until);
            if sb.tail_polled {
                tail_polled = true;
            }
            checked_slots.clear();
            continue;
        }
        macro_rules! emit_poll {
            ($live:expr, $steps:expr) => {
                checked_slots.clear();
                poll_control(
                    &mut builder,
                    pointer_type,
                    context_ptr,
                    control_ptr,
                    budget,
                    slow_signature,
                    exit,
                    roots,
                    $live,
                    published_roots,
                    &registers,
                    $steps,
                );
            };
        }
        let instruction = &function.instructions[index];
        debug::set_location(module, &mut builder, instruction.source);
        let early_count = match instruction.operation {
            Operation::Loop(ref initials) => {
                if !block_terminated && deferred_steps > 0 {
                    let pre_live =
                        crate::emit::remap_pre_loop_roots(&plan.at[index], index, initials);
                    emit_poll!(&pre_live, deferred_steps as i64);
                    deferred_steps = 0;
                }
                // Charge pure-scalar loop headers once on entry and on every
                // backedge (`EndLoop` / `Continue`), publishing pre-loop roots.
                let mut header_steps = 0;
                if !block_terminated {
                    let start = index + initials.len();
                    header_steps =
                        control::scalar_header_steps(function, analysis, start, roots.is_some());
                    if header_steps != 0 {
                        let pre_live =
                            crate::emit::remap_pre_loop_roots(&plan.at[index], index, initials);
                        emit_poll!(&pre_live, header_steps as i64);
                        prepaid_until = start + header_steps - 1;
                    }
                }
                control::emit_loop_entry(
                    &mut builder,
                    &mut loops,
                    initials,
                    header_steps,
                    &mut registers,
                    context_ptr,
                    block_terminated,
                    &mut published_roots,
                )
            }
            Operation::EndIf(ref values) => {
                checked_slots.pop_scope();
                let outer_terminated = branches.last().is_some_and(|b| b.3);
                if !outer_terminated && !block_terminated && deferred_steps > 0 {
                    let pre_merge_live =
                        crate::emit::remap_pre_loop_roots(&plan.at[index], index, values);
                    emit_poll!(&pre_merge_live, deferred_steps as i64);
                    deferred_steps = 0;
                }
                control::emit_end_if_entry(
                    &mut builder,
                    &mut branches,
                    values,
                    &mut registers,
                    context_ptr,
                    &mut block_terminated,
                    &mut published_roots,
                )?
            }
            _ => 0usize,
        };
        if block_terminated
            && !matches!(
                instruction.operation,
                Operation::Loop(_)
                    | Operation::While(_, _)
                    | Operation::EndLoop(_)
                    | Operation::If(_)
                    | Operation::Else(_)
                    | Operation::EndIf(_)
            )
        {
            registers.push(context_ptr);
            index += 1;
            continue;
        }
        let no_op_heap = analysis.is_no_op_heap(index);
        let tail_call = matches!(instruction.operation, Operation::Call { .. })
            && calls::is_tail_call(function, kind, index);
        if !(block_terminated || no_op_heap || tail_call)
            && needs_inline_roots(&instruction.operation)
        {
            let live = plan.at[index].as_slice();
            if !is_inline_alloc_op(function, &instruction.operation) {
                publish_roots_incremental(
                    &mut builder,
                    pointer_type,
                    roots,
                    live,
                    published_roots,
                    &registers,
                );
                published_roots = Some(live);
            } else if published_roots != Some(live) {
                published_roots = None;
            }
        }
        if block_terminated || index < prepaid_until {
            deferred_steps = 0;
        } else if !tail_call
            && (is_deferrable_op(&instruction.operation) || no_op_heap)
            && deferred_steps < DEFER_POLL_MAX
        {
            deferred_steps += 1;
        } else {
            let next_header = match &instruction.operation {
                Operation::EndLoop(_) => loops.last().map_or(0, |entry| entry.2),
                Operation::Continue { depth, .. } => loops
                    .len()
                    .checked_sub(*depth + 1)
                    .and_then(|index| loops.get(index))
                    .map_or(0, |entry| entry.2),
                _ => 0,
            };
            let step_charge = (deferred_steps + 1 + usize::from(tail_call) + next_header) as i64;
            emit_poll!(&plan.at[index], step_charge);
            if published_roots != Some(plan.at[index].as_slice()) {
                published_roots = None;
            }
            deferred_steps = 0;
        }
        if no_op_heap {
            let value = if let Some(target) = analysis.forwarded[index] {
                registers[target]
            } else {
                builder.ins().iconst(types::I64, 0)
            };
            registers.push(value);
            index += 1;
            continue;
        }
        checked_slots.before_op(&instruction.operation, prepared.json.contains(index));
        let value = match instruction.operation {
            _ if prepared.json.contains(index) => prepared.json.emit(
                &mut builder,
                &mut payloads,
                index,
                &registers,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output.ok_or("missing JSON scratch")?,
                exit,
            ),
            Operation::Call {
                function: callee_idx,
                ref arguments,
            } => calls::emit_call_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                roots,
                function,
                &callees,
                callee_idx,
                prepared.borrowed_parameters[callee_idx],
                arguments,
                &registers,
                exit,
                tail_call,
                self_loop_header,
                &mut block_terminated,
            ),
            Operation::SendSelf { .. }
            | Operation::SendAfterSelf { .. }
            | Operation::Send { .. }
            | Operation::SendActor { .. }
            | Operation::SendAfter { .. }
            | Operation::SendAfterActor { .. }
            | Operation::Monitor { .. }
            | Operation::Hostcall { .. }
            | Operation::AsyncHostcall { .. }
            | Operation::SelfPid
            | Operation::StopSelf
            | Operation::SpawnSelf { .. }
            | Operation::SpawnActor { .. }
            | Operation::Request { .. }
            | Operation::RequestActor { .. }
            | Operation::CancelRequest(_)
            | Operation::CancelTimer(_)
            | Operation::Demonitor(_)
            | Operation::DeferReply
            | Operation::CompleteReply { .. }
            | Operation::SuperviseSpawn { .. }
            | Operation::SuperviseChildPid { .. }
            | Operation::SuperviseStartDynamic { .. }
            | Operation::SuperviseStopDynamic { .. }
            | Operation::SuperviseDynamicCount => effects::emit_effect_op(
                &mut builder,
                pointer_type,
                context_ptr,
                control_ptr,
                budget,
                effect_signature,
                effect_arguments,
                function,
                &instruction.operation,
                instruction.ty,
                &registers,
                exit,
            )?,
            Operation::Loop(_) => {
                if block_terminated {
                    context_ptr
                } else {
                    builder.ins().iconst(types::I64, 0)
                }
            }
            Operation::While(condition, ref exit_values) => control::emit_while(
                &mut builder,
                &loops,
                condition,
                exit_values,
                &registers,
                context_ptr,
                block_terminated,
            )?,
            Operation::EndLoop(ref values) => {
                control::emit_end_loop(
                    &mut builder,
                    &mut loops,
                    values,
                    &mut registers,
                    context_ptr,
                    &mut block_terminated,
                    &mut published_roots,
                )?;
                index += values.len();
                continue;
            }
            Operation::Break { depth, ref values } => control::emit_break(
                &mut builder,
                &loops,
                depth,
                values,
                &registers,
                context_ptr,
                &mut block_terminated,
            )?,
            Operation::Continue { depth, ref values } => control::emit_continue(
                &mut builder,
                &loops,
                depth,
                values,
                &registers,
                context_ptr,
                &mut block_terminated,
            )?,
            Operation::Return { state, reply } => control::emit_return(
                &mut builder,
                kind,
                state,
                reply,
                &registers,
                context_ptr,
                budget,
                roots,
                exit,
                &mut block_terminated,
                deferred_fault_frame.is_some(),
            ),
            Operation::If(condition) => control::emit_if(
                &mut builder,
                &mut branches,
                condition,
                &registers,
                context_ptr,
                block_terminated,
            ),
            Operation::Else(ref values) => control::emit_else(
                &mut builder,
                &mut branches,
                values,
                &registers,
                context_ptr,
                &mut block_terminated,
                &mut published_roots,
            )?,
            Operation::EndIf(_) => {
                if block_terminated {
                    context_ptr
                } else {
                    builder.ins().iconst(types::I64, 0)
                }
            }
            Operation::PhiValue(_) => unreachable!("phi values are consumed with owner op"),
            ref op if matches!(op, Operation::IntToRequestId(_)) || is_pure_scalar(op) => {
                emit_pure_scalar(
                    &mut builder,
                    op,
                    frame::scalar_params(kind, &parameters),
                    &registers,
                    &register_types,
                    exit,
                )
            }
            Operation::StringLiteral(ref value) => literals::emit_literal_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                literals[index],
                wings_abi::HEAP_STRING_LITERAL,
                value.len(),
                exit,
            )?,
            Operation::FormatString {
                ref blob,
                ref pieces,
                ref arguments,
            } => literals::emit_format_string_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                literals[index],
                function,
                blob.len(),
                pieces,
                arguments,
                index,
                analysis,
                &plan.at[index + 1],
                &registers,
                exit,
            )?,
            Operation::BytesLiteral(ref value) => literals::emit_literal_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                literals[index],
                wings_abi::HEAP_BYTES_LITERAL,
                value.len(),
                exit,
            )?,
            Operation::IntToString(operand)
            | Operation::FloatToString(operand)
            | Operation::BoolToString(operand) => literals::emit_to_string_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output,
                match instruction.operation {
                    Operation::IntToString(_) => wings_abi::HEAP_INT_TO_STRING,
                    Operation::FloatToString(_) => wings_abi::HEAP_FLOAT_TO_STRING,
                    _ => wings_abi::HEAP_BOOL_TO_STRING,
                },
                registers[operand],
                exit,
            )?,
            Operation::Fail(None) => crate::emit::heap::emit_fail_none(&mut builder, exit),
            ref op if frame::is_heap_op(op) => emit_heap_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                heap_signature,
                heap_output.ok_or("missing heap operation scratch")?,
                function,
                op,
                index,
                analysis,
                reuse_donors[index].map(|reg| registers[reg]),
                roots,
                &plan.at[index],
                &plan.at[index + 1],
                &registers,
                &mut checked_slots,
                exit,
            ),
            _ => unreachable!("non-heap operation handled above"),
        };
        if early_count == 0 {
            registers.push(value);
            index += 1;
        } else {
            index += early_count;
        }
    }
    if !tail_polled && !block_terminated {
        poll_control(
            &mut builder,
            pointer_type,
            context_ptr,
            control_ptr,
            budget,
            slow_signature,
            exit,
            roots,
            &plan.at[function.instructions.len()],
            published_roots,
            &registers,
            (deferred_steps + 1) as i64,
        );
    }
    frame::emit_epilogue(
        builder,
        pointer_type,
        kind,
        function,
        &registers,
        exit,
        roots,
        context_ptr,
        budget,
        block_terminated,
        deferred_fault_frame,
    );
    if matches!(kind, BodyKind::InlineLeafHandler { .. }) {
        frame::try_finalize_inline_function(module, identifier, &mut context, max_frame_bytes)
    } else {
        frame::finalize_function(module, identifier, &mut context, name, max_frame_bytes).map(Some)
    }
}
