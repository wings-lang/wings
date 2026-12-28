use super::direct::{direct_inline_effect, direct_unexpected_slow};
use super::fibers::{
    FiberCommand, FiberEvent, FiberStart, PreparedDirect, PreparedFiber, ReusableControl,
};
use super::*;

impl PreparedDirect {
    #[inline]
    pub(crate) fn release(mut self, fibers: &mut WorkerFibers, process_account: &ResourceAccount) {
        if let Some((tenant_charge, bytes)) = self.fast_borrowed.take() {
            process_account.sub_bytes_local(bytes);
            if fibers.direct_parked.is_none() {
                fibers.direct_parked = Some(tenant_charge);
            }
            return;
        }
        if let Some((pool, lease)) = self.stack_lease.take() {
            match lease {
                crate::stack_pool::DirectStackLease::Borrowed {
                    tenant_charge,
                    process,
                    bytes,
                } if fibers.direct_parked.is_none() => {
                    process.sub_bytes_local(bytes);
                    pool.release_direct_active_only();
                    fibers.direct_parked = Some(tenant_charge);
                }
                crate::stack_pool::DirectStackLease::Cold(mut charge) => {
                    if fibers.direct_parked.is_none() && pool.try_transfer_to_tenant(&mut charge) {
                        pool.release_direct_active_only();
                        fibers.direct_parked = Some(charge);
                    } else {
                        pool.release_direct_stack_charge(
                            crate::stack_pool::DirectStackLease::Cold(charge),
                        );
                    }
                }
                other => pool.release_direct_stack_charge(other),
            }
        }
    }

    pub(crate) fn run_parts(
        &self,
        process: ProcessStateMut<'_>,
        call: DirectCall<'_>,
        batch_ctx: &mut DirectBatchContext,
    ) -> (ExecutionSnapshot, Result<ExecutionStatus, String>) {
        if let Some(direct_entry) = process
            .module
            .inner
            .direct_entries
            .get(call.handler)
            .copied()
            .flatten()
        {
            let initial_budget = call.max_steps.min(call.slice_steps);
            let mut io = wings_abi::DirectScalarIo {
                output: ScalarOutput::default(),
                budget: initial_budget,
                args_ptr: call.arguments.as_ptr(),
            };
            // SAFETY: `direct_entry` is a trusted direct handler for `module` and `arguments`/`io` are valid.
            let status = unsafe {
                wings_abi::call_direct_scalar_entry(
                    direct_entry,
                    *process.state,
                    call.arguments,
                    call.cancellation.as_atomic(),
                    &mut io,
                )
            };
            let remaining_steps = call
                .max_steps
                .saturating_sub(initial_budget.saturating_sub(io.budget));
            let result = crate::finish_invocation_parts(
                process,
                call.handler,
                InvocationOutcome::scalar(status, io.output),
            );
            let snapshot = ExecutionSnapshot {
                phase: if result.is_ok() {
                    ExecutionPhase::Complete
                } else {
                    ExecutionPhase::Failed
                },
                fault: if result.is_err() {
                    Some(
                        ExecutionFault::from_status(status)
                            .unwrap_or(ExecutionFault::InvalidOutput),
                    )
                } else {
                    None
                },
                max_steps: call.max_steps,
                remaining_steps,
                heap: None,
                fault_stack: FaultStack::default(),
            };
            return (snapshot, result);
        }
        let old_state = *process.state;
        let ctx = &mut batch_ctx.context;
        if !batch_ctx.initialized {
            ctx.control = call.cancellation.as_atomic();
            ctx.slow_path = Some(direct_unexpected_slow);
            ctx.stack_limit = self.native_stack_limit;
            ctx.heap_call = process
                .heap
                .as_ref()
                .map(|_| crate::aot_heap::heap_call as wings_abi::HeapCall);
            ctx.heap_data = process
                .heap
                .as_deref_mut()
                .map_or(std::ptr::null_mut(), |h| std::ptr::from_mut(h).cast());
            // SAFETY: `ctx.heap_data` points to `heap` (if `Some`), which stays pinned on the heap for this batch.
            unsafe { AotHeap::sync_to_context_ptr(ctx) };
            batch_ctx.initialized = true;
        }
        ctx.remaining_steps = call.max_steps;
        ctx.slice_remaining = call.slice_steps;
        ctx.roots = std::ptr::null();
        ctx.data = call.inline.map_or(std::ptr::null_mut(), |target| {
            std::ptr::from_ref(target).cast_mut().cast()
        });
        ctx.self_pid = call.inline.map_or(0, |target| target.inline_self_pid());
        ctx.effect_call = call
            .inline
            .map(|_| direct_inline_effect as wings_abi::EffectCall);
        ctx.output = ScalarOutput::default();
        ctx.fault_stack.clear();
        let entry = process.module.inner.entries[call.handler];
        // SAFETY: `entry` is a trusted handler for `module`, and `ctx` holds live control/heap/inline pointers.
        let status = unsafe { wings_abi::call_scalar_entry(entry, old_state, call.arguments, ctx) };
        let output = ctx.output;
        let inline_heap_writes = ctx.heap_inline_allocs != 0;
        #[cfg(feature = "transfer-probe")]
        let inline_heap_writes = inline_heap_writes || ctx.heap_inline_reuses != 0;
        if inline_heap_writes {
            // SAFETY: `ctx.heap_data` still points to `heap` for this invocation.
            unsafe { AotHeap::sync_from_context_ptr(ctx) };
        }
        let status = if ctx.roots.is_null() {
            status
        } else {
            wings_abi::STATUS_INVALID_ROOT
        };
        let remaining_steps = ctx.remaining_steps;
        let has_heap = process.heap.is_some();
        let result = crate::finish_invocation_parts(
            process,
            call.handler,
            InvocationOutcome::scalar(status, output),
        );
        if output.state != old_state && has_heap {
            // Non-FBIP state replacement may have recycled a sole leaf slot;
            // re-sync `heap_free_hint` / table pointers for the next batch step.
            // SAFETY: `ctx.heap_data` still points to `heap` (checked `has_heap`).
            unsafe { AotHeap::sync_to_context_ptr(ctx) };
        }
        let fault_stack = if result.is_err() {
            ctx.fault_stack
        } else {
            FaultStack::default()
        };
        let snapshot = ExecutionSnapshot {
            phase: if result.is_ok() {
                ExecutionPhase::Complete
            } else {
                ExecutionPhase::Failed
            },
            fault: if result.is_err() {
                Some(ExecutionFault::from_status(status).unwrap_or(ExecutionFault::InvalidOutput))
            } else {
                None
            },
            max_steps: call.max_steps,
            remaining_steps,
            heap: None,
            fault_stack,
        };
        (snapshot, result)
    }
}

impl PreparedFiber {
    pub(crate) fn into_ready_task(
        mut self,
        fibers: &WorkerFibers,
        mut process: ScalarProcess,
        call: FiberCall<'_>,
        cancellation: &CancellationToken,
    ) -> Result<
        ScalarTask,
        (
            ScalarProcess,
            Option<crate::scheduler::BoxedEnvelopePayload>,
            String,
        ),
    > {
        let FiberCall {
            handler,
            arguments,
            payload,
            max_steps,
            inline,
        } = call;
        let snapshot = ExecutionSnapshot {
            phase: ExecutionPhase::Ready,
            fault: None,
            max_steps,
            remaining_steps: max_steps,
            heap: process.heap_stats(),
            fault_stack: FaultStack::default(),
        };
        let entry = process.module.inner.entries[handler];
        let module = payload.is_some().then(|| process.module.clone());
        let start = FiberStart {
            entry,
            state: process.state,
            arguments: arguments.as_ptr(),
            argument_count: arguments.len(),
            max_steps,
            slice_remaining: None,
            cancellation: cancellation.flag.word_ptr(),
            heap: process.heap.take(),
            effects_enabled: true,
            inline,
            payload,
            module,
            handler_index: handler,
        };
        self.active._cancellation = Some(cancellation.clone());
        let Some(coroutine) = self.active.coroutine.as_mut() else {
            process.heap = start.heap;
            return Err((
                process,
                start.payload,
                "prepared reusable coroutine is missing".into(),
            ));
        };
        let primed = coroutine.resume(FiberCommand::Start(start));
        if !matches!(primed, CoroutineResult::Yield(FiberEvent::Primed)) {
            return Err((process, None, "reusable fiber failed to prime".into()));
        }
        let invocation = Invocation {
            handler,
            backend: Some(InvocationBackend::Reusable(self.active)),
            snapshot,
            effect: None,
            acknowledgement: None,
            preemption: fibers.preemption.clone(),
            _charge: self.control_charge,
        };
        Ok(ScalarTask {
            invocation: Some(invocation),
            process,
            last: None,
            effects_enabled: true,
        })
    }

    pub(crate) fn run_first_slice(
        mut self,
        fibers: &mut WorkerFibers,
        mut process: ScalarProcess,
        call: FiberCall<'_>,
        slice: FirstSliceControl<'_>,
        make_cancellation: impl FnOnce() -> CancellationToken,
    ) -> Result<
        (
            ScalarProcess,
            ExecutionSnapshot,
            Result<ExecutionStatus, String>,
        ),
        Box<ScalarTask>,
    > {
        let FiberCall {
            handler,
            arguments,
            payload,
            max_steps,
            inline,
        } = call;
        let FirstSliceControl {
            slice_steps,
            cancellation,
        } = slice;
        let initial_heap = process.heap_stats();
        let entry = process.module.inner.entries[handler];
        let module = payload.is_some().then(|| process.module.clone());
        let start = FiberStart {
            entry,
            state: process.state,
            arguments: arguments.as_ptr(),
            argument_count: arguments.len(),
            max_steps,
            slice_remaining: Some(slice_steps),
            cancellation: std::ptr::from_ref(cancellation),
            heap: process.heap.take(),
            effects_enabled: true,
            inline,
            payload,
            module,
            handler_index: handler,
        };
        let Some(coroutine) = self.active.coroutine.as_mut() else {
            process.heap = start.heap;
            let snapshot = ExecutionSnapshot {
                phase: ExecutionPhase::Failed,
                fault: Some(ExecutionFault::InvalidControl),
                max_steps,
                remaining_steps: max_steps,
                heap: initial_heap,
                fault_stack: FaultStack::default(),
            };
            return Ok((
                process,
                snapshot,
                Err("prepared reusable coroutine is missing".into()),
            ));
        };
        let step = coroutine.resume(FiberCommand::Start(start));
        match step {
            CoroutineResult::Yield(FiberEvent::Complete {
                status,
                output,
                heap,
                checkpoint,
                fault_stack,
            }) => {
                if let (Some(coroutine), Some(mut stack_charge)) = (
                    self.active.coroutine.take(),
                    self.active.stack_charge.take(),
                ) {
                    if let Some(control) = self.control_charge.take() {
                        stack_charge.merge(control);
                    }
                    let pool = self.active.pool.clone();
                    fibers.recycle(coroutine, stack_charge, pool);
                }
                process.heap = heap;
                let result = process.finish_invocation(handler, status, output, None, None, None);
                let snapshot = ExecutionSnapshot {
                    phase: if result.is_ok() {
                        ExecutionPhase::Complete
                    } else {
                        ExecutionPhase::Failed
                    },
                    fault: if result.is_err() {
                        Some(
                            ExecutionFault::from_status(status)
                                .unwrap_or(ExecutionFault::InvalidOutput),
                        )
                    } else {
                        None
                    },
                    max_steps,
                    remaining_steps: checkpoint.remaining_steps,
                    heap: checkpoint.heap,
                    fault_stack,
                };
                Ok((process, snapshot, result))
            }
            CoroutineResult::Yield(FiberEvent::Suspended(checkpoint)) => {
                if let Some(requested_at) = checkpoint.yield_requested {
                    fibers.preemption.confirm_yield(requested_at);
                }
                self.active._cancellation = Some(make_cancellation());
                let snapshot = ExecutionSnapshot {
                    phase: ExecutionPhase::Suspended,
                    fault: None,
                    max_steps,
                    remaining_steps: checkpoint.remaining_steps,
                    heap: checkpoint.heap.or(initial_heap),
                    fault_stack: FaultStack::default(),
                };
                let invocation = Invocation {
                    handler,
                    backend: Some(InvocationBackend::Reusable(self.active)),
                    snapshot,
                    effect: checkpoint.effect,
                    acknowledgement: None,
                    preemption: fibers.preemption.clone(),
                    _charge: self.control_charge,
                };
                Err(Box::new(ScalarTask {
                    invocation: Some(invocation),
                    process,
                    last: None,
                    effects_enabled: true,
                }))
            }
            CoroutineResult::Yield(FiberEvent::Primed) | CoroutineResult::Return(()) => {
                let snapshot = ExecutionSnapshot {
                    phase: ExecutionPhase::Failed,
                    fault: Some(ExecutionFault::InvalidControl),
                    max_steps,
                    remaining_steps: max_steps,
                    heap: initial_heap,
                    fault_stack: FaultStack::default(),
                };
                Ok((
                    process,
                    snapshot,
                    Err("reusable fiber terminated unexpectedly".into()),
                ))
            }
        }
    }
}

pub(super) fn new_reusable_coroutine(
    stack: FiberStack,
    preemption: PreemptionToken,
) -> ReusableCoroutine {
    let stack_limit = stack.managed_limit();
    Coroutine::with_stack(stack, move |yielder, mut command| {
        let mut arguments = [0i64; 64];
        loop {
            let FiberCommand::Start(mut start) = command else {
                return;
            };
            if start.argument_count != 0 {
                // SAFETY: Caller passes a live slice of `start.argument_count <= 64` `i64`s for this resume.
                let src =
                    unsafe { std::slice::from_raw_parts(start.arguments, start.argument_count) };
                arguments[..start.argument_count].copy_from_slice(src);
            }
            let mut output = ScalarOutput::default();
            let slice_remaining = match start.slice_remaining {
                Some(steps) => steps,
                None => match yielder.suspend(FiberEvent::Primed) {
                    FiberCommand::Run(steps) => steps,
                    _ => {
                        drop(start.inline.take());
                        drop(start.payload.take());
                        drop(start.module.take());
                        let checkpoint = Checkpoint {
                            remaining_steps: start.max_steps,
                            heap: start.heap.as_deref().map(AotHeap::stats),
                            effect: None,
                            yield_requested: None,
                        };
                        command = yielder.suspend(FiberEvent::Complete {
                            status: STATUS_CANCELLED,
                            output,
                            heap: start.heap,
                            checkpoint,
                            fault_stack: FaultStack::default(),
                        });
                        continue;
                    }
                },
            };
            let combined_control = std::sync::atomic::AtomicU32::new(0);
            // SAFETY: `start.cancellation` is kept alive for the fiber's execution via `ActiveReusableFiber`
            // (or the caller's stack frame on the synchronous first slice), and `preemption` lives on this stack.
            let mirror_guard = unsafe {
                crate::control_flag::ControlMirrorGuard::bind_raw(
                    start.cancellation,
                    preemption.flag.word_ptr(),
                    &combined_control,
                )
            };
            let mut control = ReusableControl {
                yielder,
                preemption: &preemption,
                inline: start.inline.as_ref(),
                budget: start.max_steps,
            };
            let mut context = ScalarContext {
                control: &combined_control,
                remaining_steps: start.max_steps,
                slice_remaining,
                slow_path: Some(suspend_reusable),
                data: std::ptr::from_mut(&mut control).cast(),
                stack_limit,
                roots: std::ptr::null(),
                heap_call: start
                    .heap
                    .as_ref()
                    .map(|_| crate::aot_heap::heap_call as wings_abi::HeapCall),
                heap_data: start.heap.as_mut().map_or(std::ptr::null_mut(), |heap| {
                    std::ptr::from_mut(&mut **heap).cast()
                }),
                heap_slots: std::ptr::null_mut(),
                heap_free_bits: std::ptr::null_mut(),
                heap_capacity: 0,
                heap_free_hint: 0,
                heap_inline_allocs: 0,
                heap_inline_reuses: 0,
                heap_empty_list: 0,
                self_pid: start
                    .inline
                    .as_ref()
                    .map_or(0, |target| target.inline_self_pid()),
                effect_call: start
                    .effects_enabled
                    .then_some(send_self_reusable as wings_abi::EffectCall),
                output: ScalarOutput::default(),
                fault_stack: wings_abi::FaultStack::default(),
            };
            let imported = if let Some(payload) = start.payload.take() {
                let res = if let Some(single) = payload.single_shared() {
                    // SAFETY: `context.heap_data` points to `start.heap` (if `Some`) for this call.
                    unsafe {
                        crate::aot_heap::import_single_shared_bytes(
                            &mut context,
                            &mut arguments[..start.argument_count],
                            single,
                        )
                    }
                } else if let Some(shared_ints) = payload.single_shared_ints() {
                    // SAFETY: `context.heap_data` points to `start.heap` (if `Some`) for this call.
                    unsafe {
                        crate::aot_heap::import_single_shared_int_list(
                            &mut context,
                            &mut arguments[..start.argument_count],
                            shared_ints,
                        )
                    }
                } else {
                    let param_types = start.module.as_ref().map(|m| {
                        m.manifest().handlers[start.handler_index]
                            .parameters
                            .as_slice()
                    });
                    let empty_bytes = BytePayload::default();
                    let lists_ref = payload.lists();
                    let bytes_ref = payload.bytes_ref().unwrap_or(&empty_bytes);
                    // SAFETY: `context.heap_data` points to `start.heap` (if `Some`) and arguments match `param_types`.
                    unsafe {
                        crate::aot_heap::import_arguments_typed(
                            &mut context,
                            &mut arguments[..start.argument_count],
                            lists_ref,
                            bytes_ref,
                            param_types,
                        )
                    }
                };
                drop(payload);
                drop(start.module.take());
                res
            } else {
                drop(start.module.take());
                Ok(())
            };
            let raw_status = match imported {
                Ok(()) => {
                    // SAFETY: `start.entry` is a trusted handler and `context` holds live control/heap pointers.
                    unsafe {
                        AotHeap::sync_to_context_ptr(&mut context);
                        let s = wings_abi::call_scalar_entry(
                            start.entry,
                            start.state,
                            &arguments[..start.argument_count],
                            &mut context,
                        );
                        AotHeap::sync_from_context_ptr(&mut context);
                        s
                    }
                }
                Err(status) => status,
            };
            output = context.output;
            // The parked coroutine keeps this frame alive until its next
            // `Start`; release actor-specific effect routes before publishing
            // completion so a cached stack cannot retain a retired mailbox.
            drop(start.inline.take());
            let status = if context.roots.is_null() {
                raw_status
            } else {
                wings_abi::STATUS_INVALID_ROOT
            };
            let checkpoint = Checkpoint {
                remaining_steps: context.remaining_steps,
                heap: start.heap.as_deref().map(AotHeap::stats),
                effect: None,
                yield_requested: None,
            };
            let fault_stack = context.fault_stack;
            if let Some(heap) = &mut start.heap {
                heap.clear_incoming();
            }
            drop(mirror_guard);
            command = yielder.suspend(FiberEvent::Complete {
                status,
                output,
                heap: start.heap,
                checkpoint,
                fault_stack,
            });
        }
    })
}
