use super::*;

pub(super) struct CoroutineSpec {
    pub entry: ScalarEntry,
    pub state: i64,
    pub arguments: InvocationArgs,
    pub max_steps: u64,
    pub effects_enabled: bool,
    pub lists: ListPayload,
    pub bytes: BytePayload,
    pub module: Option<ScalarModule>,
    pub handler_index: Option<usize>,
    pub output_types: [wings_abi::ValueType; 2],
}

pub(super) fn new_coroutine(
    spec: CoroutineSpec,
    cancellation: &CancellationToken,
    preemption: &PreemptionToken,
    stack: PooledStack,
    heap: &mut Option<Box<AotHeap>>,
) -> Result<ExecutionCoroutine, String> {
    let CoroutineSpec {
        entry,
        state,
        arguments: mut owned_arguments,
        max_steps,
        effects_enabled,
        lists,
        bytes,
        module,
        handler_index,
        output_types,
    } = spec;
    let stack_limit = stack.managed_limit();
    let cancellation = cancellation.clone();
    let preemption = preemption.clone();
    let mut heap = heap.take();
    let coroutine = Coroutine::with_stack(stack, move |yielder, command| {
        let ResumeCommand::Run(slice_remaining) = command else {
            let checkpoint = Checkpoint {
                remaining_steps: max_steps,
                heap: heap.as_deref().map(AotHeap::stats),
                effect: None,
                yield_requested: None,
            };
            return (
                STATUS_CANCELLED,
                ScalarOutput::default(),
                heap,
                checkpoint,
                FaultStack::default(),
                None,
                None,
                None,
            );
        };
        let combined_control = std::sync::atomic::AtomicU32::new(0);
        let mirror_guard = crate::control_flag::ControlMirrorGuard::bind(
            &cancellation.flag,
            &preemption.flag,
            &combined_control,
        );
        let mut control = InvocationControl {
            yielder,
            preemption: &preemption,
            module: module.as_ref(),
        };
        let mut context = ScalarContext {
            control: &combined_control,
            remaining_steps: max_steps,
            slice_remaining,
            slow_path: Some(suspend_scalar),
            data: std::ptr::from_mut(&mut control).cast(),
            stack_limit,
            roots: std::ptr::null(),
            heap_call: heap
                .as_ref()
                .map(|_| crate::aot_heap::heap_call as wings_abi::HeapCall),
            heap_data: heap.as_mut().map_or(std::ptr::null_mut(), |heap| {
                std::ptr::from_mut(&mut **heap).cast()
            }),
            heap_slots: std::ptr::null_mut(),
            heap_free_bits: std::ptr::null_mut(),
            heap_capacity: 0,
            heap_free_hint: 0,
            heap_inline_allocs: 0,
            heap_inline_reuses: 0,
            heap_empty_list: 0,
            self_pid: 0,
            effect_call: effects_enabled.then_some(send_self as wings_abi::EffectCall),
            output: ScalarOutput::default(),
            fault_stack: wings_abi::FaultStack::default(),
        };
        let param_types = module.as_ref().map(|m| match handler_index {
            Some(idx) => m.manifest().handlers[idx].parameters.as_slice(),
            None => m.manifest().init_parameters.as_slice(),
        });
        // SAFETY: `context.heap_data` points to `heap` (if `Some`), and `owned_arguments`
        // matches the handler or initializer parameter schema.
        let imported = unsafe {
            crate::aot_heap::import_arguments_typed(
                &mut context,
                owned_arguments.as_mut_slice(),
                &lists,
                &bytes,
                param_types,
            )
        };
        drop(bytes);
        let status = match imported {
            Ok(()) => {
                // SAFETY: `entry` is a trusted module entry point and `context` holds valid
                // control, stack-limit, and `heap_data` pointers for the duration of the call.
                unsafe {
                    AotHeap::sync_to_context_ptr(&mut context);
                    let s = wings_abi::call_scalar_entry(
                        entry,
                        state,
                        owned_arguments.as_mut_slice(),
                        &mut context,
                    );
                    AotHeap::sync_from_context_ptr(&mut context);
                    s
                }
            }
            Err(status) => status,
        };
        let output = context.output;
        let mut status = if context.roots.is_null() {
            status
        } else {
            wings_abi::STATUS_INVALID_ROOT
        };
        let mut list = None;
        let mut bytes = None;
        let mut record = None;
        let is_int_list_reply = module
            .as_ref()
            .map(|m| m.manifest().schema_set().is_int_list(output_types[1]))
            .unwrap_or_else(|| {
                heap.as_ref().is_some_and(|h| {
                    matches!(
                        output_types[1],
                        wings_abi::ValueType::ListRef(idx)
                            if h.list_schemas().get(usize::from(idx)) == Some(&wings_abi::ValueType::Int)
                    )
                })
            });
        if status == STATUS_OK && is_int_list_reply {
            let roots = [output.reply as u64, output.state as u64];
            let frame = wings_abi::ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: 1 + usize::from(output_types[0].is_reference()),
            };
            context.roots = &frame;
            let mut arguments = [output.reply];
            // SAFETY: `context.heap_data` points to `heap` and `context.roots` pins `frame` on this stack.
            match unsafe { crate::aot_heap::export_lists(&mut context, &mut arguments, 1) } {
                Ok(payload) => {
                    let copied = heap
                        .as_ref()
                        .ok_or(wings_abi::STATUS_INVALID_ROOT)
                        .and_then(|heap| {
                            if let Some(shared) = &payload.shared_ints {
                                let mut vals = [0i64; crate::message_values::MAX_LIST_ELEMENTS];
                                let len = shared.len as usize;
                                crate::heap::decode_int_slice_all(
                                    &shared.data,
                                    shared.start as usize,
                                    len,
                                    &mut vals[..len],
                                );
                                IntListReply::copy(heap.account(), &vals[..len])
                                    .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)
                            } else {
                                IntListReply::copy(heap.account(), payload.values.as_slice())
                                    .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)
                            }
                        });
                    match copied {
                        Ok(value) => list = Some(ListReply::Int(value)),
                        Err(error) => status = error,
                    }
                }
                Err(wings_abi::STATUS_SEND_REJECTED) => status = wings_abi::STATUS_REPLY_REJECTED,
                Err(error) => status = error,
            }
            context.roots = std::ptr::null();
        }
        if status == STATUS_OK
            && !is_int_list_reply
            && matches!(
                output_types[1],
                wings_abi::ValueType::ListRef(_) | wings_abi::ValueType::MapRef(_)
            )
        {
            let roots = [output.reply as u64, output.state as u64];
            let frame = wings_abi::ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: 1 + usize::from(output_types[0].is_reference()),
            };
            context.roots = &frame;
            let expected = module
                .as_ref()
                .map(|m| (output_types[1], m.manifest().schema_set()));
            let exported = if output_types[1].is_map() {
                // SAFETY: `context.heap_data` points to `heap` and `context.roots` pins `frame`.
                unsafe {
                    crate::aot_heap::export_typed_map_root_charged(
                        &mut context,
                        output.reply,
                        wings_abi::STATUS_REPLY_REJECTED,
                        expected,
                    )
                }
            } else {
                // SAFETY: `context.heap_data` points to `heap` and `context.roots` pins `frame`.
                unsafe {
                    crate::aot_heap::export_typed_list_root_charged(
                        &mut context,
                        output.reply,
                        wings_abi::STATUS_REPLY_REJECTED,
                        expected,
                    )
                }
            };
            match exported {
                Ok((typed_val, stats, prepaid)) => {
                    let schema_ok = match expected {
                        Some((ty, schemas)) => {
                            let mut v_nodes = 0usize;
                            let mut v_bytes = 0usize;
                            let budget = heap
                                .as_ref()
                                .map_or_else(crate::MessageTransferBudget::default, |h| {
                                    h.transfer_budget()
                                });
                            typed_val
                                .validate_against_budget(
                                    ty,
                                    schemas,
                                    0,
                                    &mut v_nodes,
                                    &mut v_bytes,
                                    budget,
                                )
                                .is_ok()
                        }
                        None => true,
                    };
                    if !schema_ok {
                        status = wings_abi::STATUS_REPLY_REJECTED;
                    } else {
                        let copied = heap
                            .as_ref()
                            .ok_or(wings_abi::STATUS_INVALID_ROOT)
                            .and_then(|heap| {
                                crate::TypedListReply::new_with_stats(
                                    heap.account(),
                                    typed_val,
                                    stats,
                                    None,
                                    prepaid,
                                )
                                .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)
                            });
                        match copied {
                            Ok(value) => list = Some(ListReply::Typed(value)),
                            Err(error) => status = error,
                        }
                    }
                }
                Err(error) => status = error,
            }
            context.roots = std::ptr::null();
        }
        if status == STATUS_OK
            && let wings_abi::ValueType::RecordRef(schema) = output_types[1]
        {
            let roots = [output.reply as u64, output.state as u64];
            let frame = wings_abi::ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: 1 + usize::from(output_types[0].is_reference()),
            };
            context.roots = &frame;
            let exported = module
                .as_ref()
                .ok_or(wings_abi::STATUS_INVALID_ROOT)
                .and_then(|module| {
                    // SAFETY: `context.heap_data` points to `heap` and `context.roots` pins `frame`.
                    unsafe {
                        crate::aot_heap::export_record_reply(
                            &mut context,
                            output.reply,
                            schema,
                            module.shared_type_schemas(),
                        )
                    }
                });
            match exported {
                Ok(value) => record = Some(value),
                Err(error) => status = error,
            }
            context.roots = std::ptr::null();
        }
        if status == STATUS_OK
            && matches!(
                output_types[1],
                wings_abi::ValueType::BytesRef
                    | wings_abi::ValueType::StringRef
                    | wings_abi::ValueType::JsonRef
            )
        {
            let roots = [output.reply as u64, output.state as u64];
            let frame = wings_abi::ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: 1 + usize::from(output_types[0].is_reference()),
            };
            context.roots = &frame;
            let mut arguments = [output.reply];
            let is_string = matches!(
                output_types[1],
                wings_abi::ValueType::StringRef | wings_abi::ValueType::JsonRef
            );
            // SAFETY: `context.heap_data` points to `heap` and `context.roots` pins `frame`.
            match unsafe {
                crate::aot_heap::export_buffers(
                    &mut context,
                    &mut arguments,
                    u64::from(!is_string),
                    u64::from(is_string),
                )
            } {
                Ok(payload) => {
                    let meta = heap
                        .as_ref()
                        .map(|heap| (heap.account().clone(), heap.transfer_budget().max_bytes));
                    let result = meta.ok_or(wings_abi::STATUS_INVALID_ROOT).and_then(
                        |(account, max_bytes)| {
                            if is_string {
                                crate::StringReply::from_validated_payload_bounded(
                                    &account, payload, max_bytes,
                                )
                                .map(BufferReply::String)
                            } else {
                                BytesReply::from_payload_bounded(&account, payload, max_bytes)
                                    .map(BufferReply::Bytes)
                                    .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)
                            }
                        },
                    );
                    match result {
                        Ok(value) => bytes = Some(value),
                        Err(error) => status = error,
                    }
                }
                Err(error) => status = error,
            }
            context.roots = std::ptr::null();
        }
        let checkpoint = Checkpoint {
            remaining_steps: context.remaining_steps,
            heap: heap.as_deref().map(AotHeap::stats),
            effect: None,
            yield_requested: None,
        };
        let fault_stack = context.fault_stack;
        if let Some(heap) = &mut heap {
            heap.clear_incoming();
        }
        drop(mirror_guard);
        (
            status,
            output,
            heap,
            checkpoint,
            fault_stack,
            list,
            bytes,
            record,
        )
    });
    Ok(coroutine)
}

pub(super) fn resume_invocation(
    process: &mut ScalarProcess,
    invocation: &mut Option<Invocation>,
    last: &mut Option<ExecutionSnapshot>,
    max_slice_steps: u64,
    fibers: Option<&mut WorkerFibers>,
) -> Result<ExecutionStatus, String> {
    let active = invocation
        .as_mut()
        .ok_or("scalar execution has already completed or was not started")?;
    if max_slice_steps == 0 {
        return Err("execution time slice must contain at least one step".into());
    }
    let acknowledgement = active.acknowledgement.take();
    let backend = active
        .backend
        .as_mut()
        .ok_or("active invocation backend is missing")?;
    match backend {
        InvocationBackend::OneShot(coroutine) => {
            let command = match acknowledgement {
                Some((status, value, bytes)) => {
                    ResumeCommand::Effect(status, value, bytes, max_slice_steps)
                }
                None => ResumeCommand::Run(max_slice_steps),
            };
            match coroutine.resume(command) {
                CoroutineResult::Yield(checkpoint) => {
                    if let Some(requested_at) = checkpoint.yield_requested {
                        active.preemption.confirm_yield(requested_at);
                    }
                    active.snapshot.phase = ExecutionPhase::Suspended;
                    active.snapshot.remaining_steps = checkpoint.remaining_steps;
                    active.snapshot.heap = checkpoint.heap;
                    active.effect = checkpoint.effect;
                    Ok(ExecutionStatus::Suspended)
                }
                CoroutineResult::Return((
                    status,
                    output,
                    heap,
                    checkpoint,
                    fault_stack,
                    list,
                    bytes,
                    record,
                )) => {
                    let handler = active.handler;
                    let mut snapshot = active.snapshot;
                    snapshot.remaining_steps = checkpoint.remaining_steps;
                    snapshot.heap = checkpoint.heap;
                    snapshot.fault_stack = fault_stack;
                    active.backend.take();
                    invocation.take();
                    process.heap = heap;
                    let result =
                        process.finish_invocation(handler, status, output, list, bytes, record);
                    snapshot.phase = if result.is_ok() {
                        ExecutionPhase::Complete
                    } else {
                        ExecutionPhase::Failed
                    };
                    snapshot.fault = if result.is_err() {
                        Some(
                            ExecutionFault::from_status(status)
                                .unwrap_or(ExecutionFault::InvalidOutput),
                        )
                    } else {
                        None
                    };
                    *last = Some(snapshot);
                    result
                }
            }
        }
        InvocationBackend::Reusable(reusable) => {
            let command = match acknowledgement {
                Some((status, value, bytes)) => {
                    FiberCommand::Effect(status, value, bytes, max_slice_steps)
                }
                None => FiberCommand::Run(max_slice_steps),
            };
            let step = reusable
                .coroutine
                .as_mut()
                .ok_or("active reusable coroutine is missing")?
                .resume(command);
            match step {
                CoroutineResult::Yield(FiberEvent::Suspended(checkpoint)) => {
                    if let Some(requested_at) = checkpoint.yield_requested {
                        active.preemption.confirm_yield(requested_at);
                    }
                    active.snapshot.phase = ExecutionPhase::Suspended;
                    active.snapshot.remaining_steps = checkpoint.remaining_steps;
                    active.snapshot.heap = checkpoint.heap;
                    active.effect = checkpoint.effect;
                    Ok(ExecutionStatus::Suspended)
                }
                CoroutineResult::Yield(FiberEvent::Complete {
                    status,
                    output,
                    heap,
                    checkpoint,
                    fault_stack,
                }) => {
                    let Some(coroutine) = reusable.coroutine.take() else {
                        return Err("completed reusable fiber is missing coroutine".into());
                    };
                    let Some(mut stack_charge) = reusable.stack_charge.take() else {
                        return Err("completed reusable fiber is missing stack charge".into());
                    };
                    if let Some(control) = active._charge.take() {
                        // Fold the invocation overhead into the stack charge so
                        // a parked fiber carries it to its next activation.
                        stack_charge.merge(control);
                    }
                    let pool = reusable.pool.clone();
                    if let Some(fibers) = fibers {
                        fibers.recycle(coroutine, stack_charge, pool);
                    } else {
                        let mut shutdown = coroutine;
                        if shutdown.started()
                            && !shutdown.done()
                            && !matches!(
                                shutdown.resume(FiberCommand::Shutdown),
                                CoroutineResult::Return(())
                            )
                        {
                            std::process::abort();
                        }
                        pool.drop_active_fiber();
                        drop(stack_charge);
                    }
                    let handler = active.handler;
                    let mut snapshot = active.snapshot;
                    snapshot.remaining_steps = checkpoint.remaining_steps;
                    snapshot.heap = checkpoint.heap;
                    snapshot.fault_stack = fault_stack;
                    active.backend.take();
                    invocation.take();
                    process.heap = heap;
                    let result =
                        process.finish_invocation(handler, status, output, None, None, None);
                    snapshot.phase = if result.is_ok() {
                        ExecutionPhase::Complete
                    } else {
                        ExecutionPhase::Failed
                    };
                    snapshot.fault = if result.is_err() {
                        Some(
                            ExecutionFault::from_status(status)
                                .unwrap_or(ExecutionFault::InvalidOutput),
                        )
                    } else {
                        None
                    };
                    *last = Some(snapshot);
                    result
                }
                CoroutineResult::Yield(FiberEvent::Primed) | CoroutineResult::Return(()) => {
                    let mut snapshot = active.snapshot;
                    snapshot.phase = ExecutionPhase::Failed;
                    snapshot.fault = Some(ExecutionFault::InvalidControl);
                    active.backend.take();
                    invocation.take();
                    *last = Some(snapshot);
                    Err("reusable fiber terminated unexpectedly".into())
                }
            }
        }
    }
}

pub(crate) use super::callbacks::{
    copy_effect_payload_with_target, runtime_checkpoint, runtime_checkpoint_batch,
};
pub(super) use super::callbacks::{
    send_self, send_self_reusable, suspend_reusable, suspend_scalar,
};
