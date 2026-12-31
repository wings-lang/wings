//! Function and handler body lowering onto LLVM IR via [`BodyEmitter`],
//! coordinating superblocks, control flow, calls, effects, and stack checks.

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
use crate::emit::heap::{CheckedSlotCache, HeapEmitCtx};
use crate::emit::{
    FrameEnv, ScalarParams, emit_heap_op, emit_pure_scalar, init_budget, is_deferrable_op,
    is_inline_alloc_op, is_pure_scalar, needs_inline_roots, poll_control,
    publish_roots_incremental,
};

/// Straight-line ops fold their step charge into the next poll (capped).
const DEFER_POLL_MAX: usize = 16;

/// Mutable per-body lowering state shared across instruction, control-flow,
/// call, effect, literal, and superblock emission helpers.
pub(super) struct BodyEmitter<'a> {
    pub(super) env: FrameEnv,
    pub(super) kind: BodyKind,
    pub(super) prepared: &'a PreparedBody,
    pub(super) register_types: Vec<wings_abi::ValueType>,
    pub(super) parameters: Vec<Value>,
    pub(super) callees: Vec<crate::llvm::FuncRef>,
    pub(super) literals: Vec<Option<crate::llvm::GlobalValue>>,
    pub(super) heap_output: Option<Value>,
    pub(super) effect_arguments: Option<Value>,
    pub(super) deferred_fault_frame: Option<u32>,
    pub(super) self_loop_header: Option<(usize, Block)>,
    pub(super) registers: Vec<Value>,
    pub(super) payloads: std::collections::BTreeMap<usize, Value>,
    pub(super) branches: Vec<control::BranchState>,
    pub(super) loops: Vec<control::LoopState>,
    pub(super) checked_slots: CheckedSlotCache,
    pub(super) prepaid_until: usize,
    pub(super) block_terminated: bool,
    pub(super) deferred_steps: usize,
    pub(super) published_roots: Option<&'a [usize]>,
    pub(super) tail_polled: bool,
}

impl<'a> BodyEmitter<'a> {
    fn emit_poll(&mut self, builder: &mut FunctionBuilder<'_>, live: &[usize], steps: i64) {
        self.checked_slots.clear();
        poll_control(
            builder,
            &self.env,
            live,
            self.published_roots,
            &self.registers,
            steps,
        );
    }

    fn emit_early_entry(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        index: usize,
    ) -> Result<usize, String> {
        let function = &self.prepared.function;
        let analysis = &self.prepared.analysis;
        let plan = &self.prepared.plan;
        match function.instructions[index].operation {
            Operation::Loop(ref initials) => {
                if !self.block_terminated && self.deferred_steps > 0 {
                    let pre_live =
                        crate::emit::remap_pre_loop_roots(&plan.at[index], index, initials);
                    let steps = self.deferred_steps as i64;
                    self.emit_poll(builder, &pre_live, steps);
                    self.deferred_steps = 0;
                }
                // Charge pure-scalar loop headers once on entry and on every
                // backedge (`EndLoop` / `Continue`), publishing pre-loop roots.
                let mut header_steps = 0;
                if !self.block_terminated {
                    let start = index + initials.len();
                    header_steps = control::scalar_header_steps(
                        function,
                        analysis,
                        start,
                        self.env.roots.is_some(),
                    );
                    if header_steps != 0 {
                        let pre_live =
                            crate::emit::remap_pre_loop_roots(&plan.at[index], index, initials);
                        self.emit_poll(builder, &pre_live, header_steps as i64);
                        self.prepaid_until = start + header_steps - 1;
                    }
                }
                Ok(control::emit_loop_entry(
                    builder,
                    self,
                    initials,
                    header_steps,
                ))
            }
            Operation::EndIf(ref values) => {
                self.checked_slots.pop_scope();
                let outer_terminated = self.branches.last().is_some_and(|b| b.3);
                if !outer_terminated && !self.block_terminated && self.deferred_steps > 0 {
                    let pre_merge_live =
                        crate::emit::remap_pre_loop_roots(&plan.at[index], index, values);
                    let steps = self.deferred_steps as i64;
                    self.emit_poll(builder, &pre_merge_live, steps);
                    self.deferred_steps = 0;
                }
                control::emit_end_if_entry(builder, self, values)
            }
            _ => Ok(0),
        }
    }

    fn emit_roots_and_safepoint(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        index: usize,
        no_op_heap: bool,
        tail_call: bool,
    ) {
        let function = &self.prepared.function;
        let plan = &self.prepared.plan;
        let operation = &function.instructions[index].operation;
        if !(self.block_terminated || no_op_heap || tail_call) && needs_inline_roots(operation) {
            let live = plan.at[index].as_slice();
            if !is_inline_alloc_op(function, operation) {
                publish_roots_incremental(
                    builder,
                    self.env.pointer_type,
                    self.env.roots,
                    live,
                    self.published_roots,
                    &self.registers,
                );
                self.published_roots = Some(live);
            } else if self.published_roots != Some(live) {
                self.published_roots = None;
            }
        }
        if self.block_terminated || index < self.prepaid_until {
            self.deferred_steps = 0;
        } else if !tail_call
            && (is_deferrable_op(operation) || no_op_heap)
            && self.deferred_steps < DEFER_POLL_MAX
        {
            self.deferred_steps += 1;
        } else {
            let next_header = match operation {
                Operation::EndLoop(_) => self.loops.last().map_or(0, |entry| entry.2),
                Operation::Continue { depth, .. } => self
                    .loops
                    .len()
                    .checked_sub(*depth + 1)
                    .and_then(|loop_idx| self.loops.get(loop_idx))
                    .map_or(0, |entry| entry.2),
                _ => 0,
            };
            let step_charge =
                (self.deferred_steps + 1 + usize::from(tail_call) + next_header) as i64;
            let live = plan.at[index].as_slice();
            self.emit_poll(builder, live, step_charge);
            if self.published_roots != Some(live) {
                self.published_roots = None;
            }
            self.deferred_steps = 0;
        }
    }

    fn emit_operation(
        &mut self,
        builder: &mut FunctionBuilder<'_>,
        index: usize,
        tail_call: bool,
    ) -> Result<Value, String> {
        let function = &self.prepared.function;
        let instruction = &function.instructions[index];
        match instruction.operation {
            _ if self.prepared.json.contains(index) => Ok(self.prepared.json.emit(
                builder,
                &self.env,
                self.heap_output.ok_or("missing JSON scratch")?,
                &mut self.payloads,
                index,
                &self.registers,
            )),
            Operation::Call {
                function: callee_idx,
                ref arguments,
            } => Ok(calls::emit_call_op(
                builder, self, callee_idx, arguments, tail_call,
            )),
            ref op if op.is_effect() => effects::emit_effect_op(builder, self, op, instruction.ty),
            Operation::Loop(_) | Operation::EndIf(_) => Ok(if self.block_terminated {
                self.env.context_ptr
            } else {
                builder.ins().iconst(types::I64, 0)
            }),
            Operation::While(condition, ref exit_values) => {
                control::emit_while(builder, self, condition, exit_values)
            }
            Operation::Break { depth, ref values } => {
                control::emit_break(builder, self, depth, values)
            }
            Operation::Continue { depth, ref values } => {
                control::emit_continue(builder, self, depth, values)
            }
            Operation::Return { state, reply } => {
                Ok(control::emit_return(builder, self, state, reply))
            }
            Operation::If(condition) => Ok(control::emit_if(builder, self, condition)),
            Operation::Else(ref values) => control::emit_else(builder, self, values),
            Operation::EndLoop(_) => unreachable!("EndLoop handled in instruction loop"),
            Operation::PhiValue(_) => unreachable!("phi values are consumed with owner op"),
            ref op if matches!(op, Operation::IntToRequestId(_)) || is_pure_scalar(op) => {
                Ok(emit_pure_scalar(
                    builder,
                    op,
                    frame::scalar_params(self.kind, &self.parameters),
                    &self.registers,
                    &self.register_types,
                    self.env.exit,
                ))
            }
            Operation::StringLiteral(ref value) => literals::emit_literal_op(
                builder,
                self,
                index,
                wings_abi::HEAP_STRING_LITERAL,
                value.len(),
            ),
            Operation::FormatString {
                ref blob,
                ref pieces,
                ref arguments,
            } => {
                literals::emit_format_string_op(builder, self, index, blob.len(), pieces, arguments)
            }
            Operation::BytesLiteral(ref value) => literals::emit_literal_op(
                builder,
                self,
                index,
                wings_abi::HEAP_BYTES_LITERAL,
                value.len(),
            ),
            Operation::IntToString(operand)
            | Operation::FloatToString(operand)
            | Operation::BoolToString(operand) => literals::emit_to_string_op(
                builder,
                self,
                match instruction.operation {
                    Operation::IntToString(_) => wings_abi::HEAP_INT_TO_STRING,
                    Operation::FloatToString(_) => wings_abi::HEAP_FLOAT_TO_STRING,
                    _ => wings_abi::HEAP_BOOL_TO_STRING,
                },
                self.registers[operand],
            ),
            Operation::Fail(None) => Ok(crate::emit::heap::emit_fail_none(builder, self.env.exit)),
            ref op if frame::is_heap_op(op) => {
                let ctx = HeapEmitCtx {
                    env: self.env,
                    output: self.heap_output.ok_or("missing heap operation scratch")?,
                    function,
                    index,
                    optimize: self.prepared.optimize,
                    analysis: &self.prepared.analysis,
                    donor: self.prepared.reuse_donors[index].map(|reg| self.registers[reg]),
                    live: &self.prepared.plan.at[index],
                    live_after: &self.prepared.plan.at[index + 1],
                    registers: &self.registers,
                };
                Ok(emit_heap_op(builder, &ctx, op, &mut self.checked_slots))
            }
            _ => unreachable!("non-heap operation handled above"),
        }
    }

    fn compile_instructions(
        &mut self,
        module: &mut ObjectModule,
        builder: &mut FunctionBuilder<'_>,
    ) -> Result<(), String> {
        let mut index = calls::setup_procedure_entry(builder, self);
        let len = self.prepared.function.instructions.len();
        while index < len {
            if self.prepared.optimize
                && !self.block_terminated
                && index >= self.prepaid_until
                && let Some(sb) = superblock::try_emit_superblock(module, builder, self, index)
            {
                index = sb.next_index;
                self.prepaid_until = self.prepaid_until.max(sb.prepaid_until);
                if sb.tail_polled {
                    self.tail_polled = true;
                }
                self.checked_slots.clear();
                continue;
            }
            let instruction = &self.prepared.function.instructions[index];
            debug::set_location(module, builder, instruction.source);
            let early_count = self.emit_early_entry(builder, index)?;
            if self.block_terminated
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
                self.registers.push(self.env.context_ptr);
                index += 1;
                continue;
            }
            let no_op_heap = self.prepared.analysis.is_no_op_heap(index);
            let tail_call = matches!(instruction.operation, Operation::Call { .. })
                && calls::is_tail_call(&self.prepared.function, self.kind, index);
            self.emit_roots_and_safepoint(builder, index, no_op_heap, tail_call);
            if no_op_heap {
                let value = if let Some(target) = self.prepared.analysis.forwarded[index] {
                    self.registers[target]
                } else {
                    builder.ins().iconst(types::I64, 0)
                };
                self.registers.push(value);
                index += 1;
                continue;
            }
            self.checked_slots
                .before_op(&instruction.operation, self.prepared.json.contains(index));
            if let Operation::EndLoop(ref values) = instruction.operation {
                control::emit_end_loop(builder, self, values)?;
                index += values.len();
                continue;
            }
            let value = self.emit_operation(builder, index, tail_call)?;
            if early_count == 0 {
                self.registers.push(value);
                index += 1;
            } else {
                index += early_count;
            }
        }
        if !self.tail_polled && !self.block_terminated {
            let live = self.prepared.plan.at[len].as_slice();
            let steps = (self.deferred_steps + 1) as i64;
            self.emit_poll(builder, live, steps);
        }
        Ok(())
    }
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
    let function = &prepared.function;
    let mut context = module.make_context();
    let pointer_type = module.target_config().pointer_type();
    frame::configure_body_signature(&mut context.func.signature, kind, pointer_type);
    let identifier = frame::declare_body(module, name, kind, &context.func.signature)?;
    debug::attach_scope(module, function, prepared.source_line, identifier, name);
    let callees: Vec<_> = ctx
        .procedures
        .iter()
        .map(|identifier| module.declare_func_in_func(*identifier, &mut context.func))
        .collect();
    let literals =
        literals::declare_literals(module, &mut context.func, function, ctx.literal_pool)?;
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
    let deferred_fault_frame = frame::enter_fault_frame(
        &mut builder,
        pointer_type,
        context_ptr,
        kind,
        function,
        ctx.fault_frame,
    );
    let visible_parameters = match kind {
        BodyKind::Procedure { arity, .. } => arity,
        _ => 5,
    };
    parameters.truncate(visible_parameters);
    if matches!(kind, BodyKind::InlineLeafHandler { .. }) {
        let (threshold_global, threshold_offset) =
            module.alloc_frame_probe(identifier, ENTRY_STACK_MARGIN);
        frame::emit_inline_stack_probe(
            &mut builder,
            pointer_type,
            context_ptr,
            threshold_global,
            threshold_offset,
        );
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
    let roots = frame::setup_shadow_roots(
        &mut builder,
        pointer_type,
        context_ptr,
        prepared.plan.capacity,
    );
    let (heap_output, effect_arguments) = frame::setup_call_scratches(
        &mut builder,
        pointer_type,
        function,
        &prepared.analysis.elided,
        prepared.uses_heap,
    );
    let register_types = function.instructions.iter().map(|i| i.ty).collect();
    let mut emitter = BodyEmitter {
        env: FrameEnv {
            pointer_type,
            context_ptr,
            control_ptr,
            budget,
            slow_signature,
            heap_signature,
            effect_signature,
            roots,
            exit,
        },
        kind,
        prepared,
        register_types,
        parameters,
        callees,
        literals,
        heap_output,
        effect_arguments,
        deferred_fault_frame,
        self_loop_header: None,
        registers: Vec::new(),
        payloads: std::collections::BTreeMap::new(),
        branches: Vec::new(),
        loops: Vec::new(),
        checked_slots: CheckedSlotCache::new(prepared.optimize),
        prepaid_until: 0,
        block_terminated: false,
        deferred_steps: 0,
        published_roots: Some(&[]),
        tail_polled: false,
    };
    emitter.compile_instructions(module, &mut builder)?;
    frame::emit_epilogue(builder, &emitter);
    if matches!(kind, BodyKind::InlineLeafHandler { .. }) {
        frame::try_finalize_inline_function(module, identifier, &mut context, max_frame_bytes)
    } else {
        frame::finalize_function(module, identifier, &mut context, name, max_frame_bytes).map(Some)
    }
}
