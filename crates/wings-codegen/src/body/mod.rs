mod calls;
mod control;
mod effects;
pub(super) mod frame;
mod literals;
mod superblock;

use super::*;
use crate::emit::{
    ScalarParams, emit_heap_op, emit_pure_scalar, init_budget, is_deferrable_op,
    is_inline_alloc_op, needs_inline_roots, poll_control, publish_roots_incremental,
};

#[derive(Clone, Copy)]
pub(super) enum BodyKind {
    Handler,
    LeafHandler,
    InlineLeafHandler {
        linkage: Linkage,
        declared_id: Option<FuncId>,
    },
    Procedure {
        index: usize,
        arity: usize,
    },
}

pub(super) struct BodyContext<'a> {
    pub(super) procedures: &'a [FuncId],
    pub(super) literal_pool: &'a mut std::collections::HashMap<Vec<u8>, crate::llvm::DataId>,
}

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
    } = ctx;
    let PreparedBody {
        function,
        analysis,
        plan,
        reuse_donors,
        ..
    } = prepared;
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    frame::configure_body_signature(&mut context.func.signature, kind, pointer_type);
    let identifier = match kind {
        BodyKind::InlineLeafHandler {
            declared_id: Some(id),
            ..
        } => id,
        BodyKind::InlineLeafHandler {
            linkage,
            declared_id: None,
        } => module
            .declare_function(name, linkage, &context.func.signature)
            .map_err(|error| error.to_string())?,
        _ => module
            .declare_function(
                &format!("{name}_body"),
                Linkage::Local,
                &context.func.signature,
            )
            .map_err(|error| error.to_string())?,
    };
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
    let mut branches: Vec<(Block, Block, bool, bool)> = Vec::new();
    let mut loops: Vec<control::LoopState> = Vec::new();
    let mut prepaid_until = 0;
    let mut block_terminated = false;
    // Straight-line operations that own no internal branch or suspension do
    // not need a safepoint of their own: their step charge folds forward into
    // the next poll-carrying instruction, which charges `deferred + 1` once.
    // The window is capped so a long run of sends or allocations cannot defer
    // flag observation without bound.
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
        if !block_terminated && index >= prepaid_until {
            if let Some(sb) = superblock::try_emit_superblock(
                &mut builder,
                pointer_type,
                context_ptr,
                control_ptr,
                budget,
                slow_signature,
                exit,
                roots,
                function,
                kind,
                &parameters,
                analysis,
                plan,
                &mut registers,
                &mut published_roots,
                &mut deferred_steps,
                index,
            ) {
                index = sb.next_index;
                if sb.tail_polled {
                    tail_polled = true;
                }
                continue;
            }
        }
        macro_rules! emit_poll {
            ($live:expr, $steps:expr) => {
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
                    &registers,
                    $steps,
                );
            };
        }
        let instruction = &function.instructions[index];
        let early_count = match instruction.operation {
            Operation::Loop(ref initials) => {
                if !block_terminated && deferred_steps > 0 {
                    let pre_live =
                        crate::emit::remap_pre_loop_roots(&plan.at[index], index, initials);
                    emit_poll!(&pre_live, deferred_steps as i64);
                    deferred_steps = 0;
                }
                // No work separates a backedge from the next header poll.
                // Charge the same header on every incoming edge, including continue.
                let mut header_steps = 0;
                if !block_terminated && roots.is_none() {
                    let start = index + initials.len();
                    header_steps = control::scalar_header_steps(function, start);
                    if header_steps != 0 {
                        emit_poll!(&[], header_steps as i64);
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
        if block_terminated || index < prepaid_until {
            deferred_steps = 0;
        } else if !tail_call
            && (is_deferrable_op(&instruction.operation) || no_op_heap)
            && deferred_steps < DEFER_POLL_MAX
        {
            deferred_steps += 1;
        } else {
            let next_header = match instruction.operation {
                Operation::EndLoop(_) | Operation::Continue(_) => {
                    loops.last().map_or(0, |entry| entry.2)
                }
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
        let inline_alloc = is_inline_alloc_op(function, &instruction.operation);
        if needs_inline_roots(&instruction.operation) && !inline_alloc && !tail_call {
            let live = plan.at[index].as_slice();
            publish_roots_incremental(
                &mut builder,
                pointer_type,
                roots,
                live,
                published_roots,
                &registers,
            );
            published_roots = Some(live);
        } else if inline_alloc && published_roots != Some(plan.at[index].as_slice()) {
            published_roots = None;
        }
        let value = match instruction.operation {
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
            | Operation::SuperviseSpawn { .. }
            | Operation::SuperviseChildPid { .. } => effects::emit_effect_op(
                &mut builder,
                pointer_type,
                context_ptr,
                budget,
                effect_signature,
                effect_arguments,
                function,
                &instruction.operation,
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
            Operation::Break(ref values) => control::emit_break(
                &mut builder,
                &loops,
                values,
                &registers,
                context_ptr,
                &mut block_terminated,
            )?,
            Operation::Continue(ref values) => control::emit_continue(
                &mut builder,
                &loops,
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
            Operation::Constant(_)
            | Operation::NullPid
            | Operation::NullRequestId
            | Operation::State
            | Operation::Argument(_)
            | Operation::Negate(_)
            | Operation::Compare(_, _, _)
            | Operation::Binary(_, _, _)
            | Operation::IntToFloat(_)
            | Operation::FloatToInt(_) => emit_pure_scalar(
                &mut builder,
                &instruction.operation,
                match kind {
                    BodyKind::Handler
                    | BodyKind::LeafHandler
                    | BodyKind::InlineLeafHandler { .. } => ScalarParams::Handler {
                        state: parameters[0],
                        inline_args: [parameters[1], parameters[2], parameters[3]],
                        args_ptr: parameters[4],
                    },
                    BodyKind::Procedure { .. } => ScalarParams::Procedure(&parameters),
                },
                &registers,
                &register_types,
                exit,
            ),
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
            | Operation::BoolToString(operand) => {
                let op = match instruction.operation {
                    Operation::IntToString(_) => wings_abi::HEAP_INT_TO_STRING,
                    Operation::FloatToString(_) => wings_abi::HEAP_FLOAT_TO_STRING,
                    _ => wings_abi::HEAP_BOOL_TO_STRING,
                };
                literals::emit_to_string_op(
                    &mut builder,
                    pointer_type,
                    context_ptr,
                    budget,
                    heap_signature,
                    heap_output,
                    op,
                    registers[operand],
                    exit,
                )?
            }
            Operation::Fail(None) => crate::emit_heap::emit_fail_none(&mut builder, exit),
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
            &registers,
            (deferred_steps + 1) as i64,
        );
    }
    frame::emit_epilogue(
        builder,
        kind,
        function,
        &registers,
        exit,
        roots,
        context_ptr,
        budget,
        block_terminated,
    );
    if matches!(kind, BodyKind::InlineLeafHandler { .. }) {
        frame::try_finalize_inline_function(module, identifier, &mut context, max_frame_bytes)
    } else {
        frame::finalize_function(module, identifier, &mut context, name, max_frame_bytes).map(Some)
    }
}
