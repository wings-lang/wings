use super::*;

pub(super) unsafe extern "C" fn suspend_reusable(context: *mut ScalarContext) -> u32 {
    let _span = crate::profiler::SpanGuard::enter(crate::profiler::SpanKind::SafepointPreempt);
    // SAFETY: Invoked via the managed slow-path ABI with the active reusable fiber's
    // valid `ScalarContext`, whose `data` points to its stack-pinned `ReusableControl`.
    let (context, control, heap) = unsafe {
        let context = &mut *context;
        AotHeap::sync_from_context_ptr(context);
        if crate::heap::torture_should_collect()
            && let Err(status) = crate::aot_heap::collect_major_torture(context)
        {
            return status;
        }
        let control = &*context.data.cast::<ReusableControl<'_>>();
        let heap = context
            .heap_data
            .cast::<AotHeap>()
            .as_ref()
            .map(AotHeap::stats);
        (context, control, heap)
    };
    let yield_requested = control.preemption.take_request();
    let checkpoint = Checkpoint {
        remaining_steps: context.remaining_steps,
        heap,
        effect: None,
        yield_requested,
    };
    match control.yielder.suspend(FiberEvent::Suspended(checkpoint)) {
        FiberCommand::Run(steps) => {
            context.slice_remaining = steps;
            STATUS_OK
        }
        _ => STATUS_CANCELLED,
    }
}

pub(super) unsafe extern "C" fn suspend_scalar(context: *mut ScalarContext) -> u32 {
    let _span = crate::profiler::SpanGuard::enter(crate::profiler::SpanKind::SafepointPreempt);
    // SAFETY: Invoked via the managed slow-path ABI with the active one-shot coroutine's
    // valid `ScalarContext`, whose `data` points to its stack-pinned `InvocationControl`.
    let (context, control, heap) = unsafe {
        let context = &mut *context;
        AotHeap::sync_from_context_ptr(context);
        if crate::heap::torture_should_collect()
            && let Err(status) = crate::aot_heap::collect_major_torture(context)
        {
            return status;
        }
        let control = &*context.data.cast::<InvocationControl<'_>>();
        let heap = context
            .heap_data
            .cast::<AotHeap>()
            .as_ref()
            .map(AotHeap::stats);
        (context, control, heap)
    };
    let yield_requested = control.preemption.take_request();
    let checkpoint = Checkpoint {
        remaining_steps: context.remaining_steps,
        heap,
        effect: None,
        yield_requested,
    };
    match control.yielder.suspend(checkpoint) {
        ResumeCommand::Run(steps) => {
            context.slice_remaining = steps;
            STATUS_OK
        }
        ResumeCommand::Cancel | ResumeCommand::Effect(_, _, _, _) => STATUS_CANCELLED,
    }
}

pub(crate) fn runtime_checkpoint(context: &mut ScalarContext, consume: bool) -> Result<(), u32> {
    if context.control.is_null() {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    loop {
        // SAFETY: `context.control` is non-null (checked above) and points to a live `AtomicU32`.
        let flags = unsafe { &*context.control }.load(Ordering::Acquire);
        if (flags & wings_abi::CONTROL_CANCELLED) != 0 {
            return Err(STATUS_CANCELLED);
        }
        if context.remaining_steps == 0 {
            return Err(wings_abi::STATUS_BUDGET_EXHAUSTED);
        }
        if context.slice_remaining == 0 || (flags & wings_abi::CONTROL_YIELD_REQUESTED) != 0 {
            let callback = context.slow_path.ok_or(wings_abi::STATUS_INVALID_CONTROL)?;
            // SAFETY: `callback` is the runtime-installed slow-path function matching `context.data`.
            let status = unsafe { callback(context) };
            if status != STATUS_OK {
                return Err(status);
            }
            continue;
        }
        if consume {
            context.remaining_steps -= 1;
            context.slice_remaining -= 1;
        }
        return Ok(());
    }
}

pub(crate) fn runtime_checkpoint_batch(
    context: &mut ScalarContext,
    max_steps: usize,
) -> Result<usize, u32> {
    if context.control.is_null() {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    // SAFETY: `context.control` is non-null (checked above) and points to a live `AtomicU32`.
    if unsafe { &*context.control }.load(Ordering::Acquire) == 0
        && context.remaining_steps > 0
        && context.slice_remaining > 0
    {
        let steps = max_steps
            .max(1)
            .min(usize::try_from(context.remaining_steps).unwrap_or(usize::MAX))
            .min(usize::try_from(context.slice_remaining).unwrap_or(usize::MAX));
        context.remaining_steps -= steps as u64;
        context.slice_remaining -= steps as u64;
        return Ok(steps);
    }
    runtime_checkpoint(context, true)?;
    Ok(1)
}

pub(crate) type CopiedEffectPayload = (
    MessageArguments,
    ListPayload,
    BytePayload,
    Option<Box<CompletionContext>>,
);

/// Validates an effect request and copies its scalar arguments plus any
/// exported list/byte payloads out of the managed heap. Shared by the
/// suspend-to-scheduler path and the inline reusable-fiber fast path; both
/// perform the same validations so either path returns identical statuses.
pub(crate) unsafe fn copy_effect_payload_with_target(
    context: &mut ScalarContext,
    decoded: wings_abi::DecodedEffectOp,
    request: &wings_abi::EffectRequest,
    export_target: Option<crate::aot_heap::ExportTarget<'_>>,
) -> Result<CopiedEffectPayload, u32> {
    use wings_abi::EffectOp;
    let count = request.count;
    let context_count = request.context_count;
    let arguments = request.arguments;
    let base_op = decoded.op;
    if count > 64
        || context_count > count
        || (context_count != 0
            && !matches!(
                base_op,
                EffectOp::Request | EffectOp::RequestActor | EffectOp::AsyncHostcall
            ))
        || (count != 0 && arguments.is_null())
        || ((request.list_mask | request.bytes_mask | request.string_mask) != 0
            && !matches!(
                base_op,
                EffectOp::SendSelf
                    | EffectOp::SendAfterSelf
                    | EffectOp::Send
                    | EffectOp::SendActor
                    | EffectOp::SendAfter
                    | EffectOp::SendAfterActor
                    | EffectOp::Request
                    | EffectOp::RequestActor
                    | EffectOp::SpawnSelf
                    | EffectOp::SpawnActor
                    | EffectOp::SuperviseSpawn
                    | EffectOp::SuperviseStartDynamic
                    | EffectOp::CompleteReply
                    | EffectOp::Hostcall
                    | EffectOp::AsyncHostcall
            ))
    {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    let buffer_mask = request.bytes_mask | request.string_mask;
    if request.bytes_mask & request.string_mask != 0
        || request.list_mask & buffer_mask != 0
        || (count < 64 && (request.list_mask | buffer_mask) >> count != 0)
    {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    let msg_count = count - context_count;
    if context_count > 0 && msg_count < 64 && (request.list_mask >> msg_count) != 0 {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    let raw_args = if count == 0 {
        &[]
    } else {
        // SAFETY: Caller guarantees `arguments` is valid and aligned for `count` `i64` reads.
        unsafe { std::slice::from_raw_parts(arguments, count) }
    };
    let mut copied = if msg_count == 0 {
        MessageArguments::default()
    } else {
        MessageArguments::try_from_slice(&raw_args[..msg_count])
            .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?
    };
    let msg_low_mask = if msg_count == 64 {
        u64::MAX
    } else {
        (1u64 << msg_count) - 1
    };
    // SAFETY: `context` holds a synced `AotHeap` pointer and `list_mask` was bounds-checked above.
    let lists = unsafe {
        crate::aot_heap::export_lists_with_target(
            context,
            copied.as_mut_slice(),
            request.list_mask,
            export_target,
        )
    }?;
    // Hostcall / AsyncHostcall payload sizes are bounded independently of the
    // cross-actor transfer budget so raising actor message budgets never
    // silently expands host I/O frames.
    let is_host_io = matches!(base_op, EffectOp::Hostcall | EffectOp::AsyncHostcall);
    let hostcall_limit = is_host_io.then_some(crate::MAX_HOSTCALL_PAYLOAD_BYTES);
    let stage = if is_host_io {
        crate::LimitStage::HostIo
    } else {
        crate::LimitStage::Send
    };
    // SAFETY: `context` holds a synced `AotHeap` pointer and buffer masks were validated above.
    let bytes = unsafe {
        crate::aot_heap::export_buffers_with_stage(
            context,
            copied.as_mut_slice(),
            request.bytes_mask & msg_low_mask,
            request.string_mask & msg_low_mask,
            hostcall_limit,
            wings_abi::STATUS_SEND_REJECTED,
            stage,
        )
    }?;
    let completion_ctx = if context_count > 0 {
        let mut ctx_args = MessageArguments::try_from_slice(&raw_args[msg_count..])
            .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
        let ctx_bytes_mask = if msg_count < 64 {
            request.bytes_mask >> msg_count
        } else {
            0
        };
        let ctx_string_mask = if msg_count < 64 {
            request.string_mask >> msg_count
        } else {
            0
        };
        // SAFETY: `context` holds a synced `AotHeap` pointer and shifted masks fit `ctx_args`.
        let ctx_bytes = unsafe {
            crate::aot_heap::export_buffers(
                context,
                ctx_args.as_mut_slice(),
                ctx_bytes_mask,
                ctx_string_mask,
            )
        }?;
        Some(Box::new(CompletionContext {
            arguments: ctx_args,
            bytes: ctx_bytes,
        }))
    } else {
        None
    };
    Ok((copied, lists, bytes, completion_ctx))
}

unsafe fn prepare_effect_checkpoint(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
    inline: Option<&crate::scheduler::EffectSendTarget>,
    self_module: Option<&ScalarModule>,
) -> Result<Checkpoint, u32> {
    // SAFETY: Caller passes either null or a valid `EffectRequest` pointer from the effect ABI.
    let Some(request) = (unsafe { request.as_ref() }) else {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    };
    if output.is_null() {
        return Err(wings_abi::STATUS_INVALID_CONTROL);
    }
    let decoded = wings_abi::DecodedEffectOp::try_from(request.operation)
        .map_err(|_| wings_abi::STATUS_INVALID_CONTROL)?;
    // Resolve optional target schema so verified pure-scalar `map<int, int>` and
    // `map<int, bool>` values share immutable HAMT roots in O(1) across `tell`,
    // `ask`, replies, `spawn`, and `send_after`.
    let resolved_target = inline
        .and_then(|t| t.resolve_export_target(decoded.op, request.target, request.handler as usize))
        .or_else(|| {
            let module = self_module?;
            crate::scheduler::resolve_self_module_export_target(
                module,
                decoded.op,
                request.handler as usize,
            )
        });
    let export_target = resolved_target.as_ref().and_then(|t| t.as_export_target());
    // SAFETY: `context` is the active handler's valid `ScalarContext`; `request` was validated non-null.
    let (context, (copied, lists, bytes, completion_ctx, record)) = unsafe {
        let context = &mut *context;
        AotHeap::sync_from_context_ptr(context);
        let payload = if decoded.op == wings_abi::EffectOp::CompleteReply {
            match wings_abi::decode_complete_reply_record(request.handler) {
                Ok(Some(schema)) => {
                    if request.count != 1
                        || request.context_count != 0
                        || (request.list_mask | request.bytes_mask | request.string_mask) != 0
                        || request.arguments.is_null()
                    {
                        return Err(wings_abi::STATUS_INVALID_CONTROL);
                    }
                    let encoded = *request.arguments;
                    let schemas = context
                        .heap_data
                        .cast::<AotHeap>()
                        .as_ref()
                        .ok_or(wings_abi::STATUS_INVALID_CONTROL)?
                        .shared_type_schemas();
                    let root_slot = encoded as u64;
                    let prev_roots = context.roots;
                    let frame = wings_abi::ShadowFrame {
                        previous: prev_roots,
                        slots: &root_slot,
                        count: 1,
                    };
                    context.roots = &frame;
                    let exported =
                        crate::aot_heap::export_record_reply(context, encoded, schema, schemas);
                    context.roots = prev_roots;
                    let record = exported?;
                    (
                        MessageArguments::default(),
                        ListPayload::default(),
                        BytePayload::default(),
                        None,
                        Some(record),
                    )
                }
                Ok(None) => {
                    let (c, l, b, ctx) =
                        copy_effect_payload_with_target(context, decoded, request, export_target)?;
                    (c, l, b, ctx, None)
                }
                Err(status) => return Err(status),
            }
        } else {
            let (c, l, b, ctx) =
                copy_effect_payload_with_target(context, decoded, request, export_target)?;
            (c, l, b, ctx, None)
        };
        (context, payload)
    };
    let boxed_effect = {
        let layout = std::alloc::Layout::new::<ProcessEffect>();
        // SAFETY: `ProcessEffect` is non-zero-sized so `layout.size() > 0`.
        let pointer = unsafe { std::alloc::alloc(layout) }.cast::<ProcessEffect>();
        if pointer.is_null() {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        // SAFETY: `pointer` is a freshly allocated, aligned block for `ProcessEffect`.
        unsafe {
            pointer.write(ProcessEffect {
                operation: decoded,
                target: request.target,
                handler: request.handler as usize,
                arguments: copied,
                context: completion_ctx,
                callback: request.callback as usize,
                timeout_ms: request.timeout_ms,
                lists,
                bytes,
                record,
            });
            Box::from_raw(pointer)
        }
    };
    // SAFETY: `context.heap_data` is either null or points to the coroutine's live `AotHeap`.
    let heap = unsafe { context.heap_data.cast::<AotHeap>().as_ref() }.map(AotHeap::stats);
    Ok(Checkpoint {
        remaining_steps: context.remaining_steps,
        heap,
        effect: Some(boxed_effect),
        yield_requested: None,
    })
}

pub(super) unsafe extern "C" fn send_self(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> u32 {
    // SAFETY: `context` is valid for this callback and `context.data` points to `InvocationControl`.
    let self_module = unsafe {
        let context_ref = &*context;
        if context_ref.data.is_null() {
            None
        } else {
            (*context_ref.data.cast::<InvocationControl<'_>>()).module
        }
    };
    // SAFETY: Invoked via the effect ABI with valid `context`, `request`, and `output` pointers.
    let checkpoint =
        match unsafe { prepare_effect_checkpoint(context, request, output, None, self_module) } {
            Ok(checkpoint) => checkpoint,
            Err(status) => return status,
        };
    // SAFETY: `context` is valid for this callback and `context.data` points to `InvocationControl`.
    let (context, control) = unsafe {
        let context = &mut *context;
        let control = &*context.data.cast::<InvocationControl<'_>>();
        (context, control)
    };
    match control.yielder.suspend(checkpoint) {
        ResumeCommand::Effect(status, value, host_bytes, steps) => {
            context.slice_remaining = steps;
            if status == STATUS_OK {
                let resolved = if let Some(bytes) = host_bytes {
                    // SAFETY: `context` holds the active coroutine's valid `AotHeap` pointer.
                    match unsafe { crate::aot_heap::allocate_host_bytes(context, &bytes) } {
                        Ok(encoded) => encoded as i64,
                        Err(err_status) => return err_status,
                    }
                } else {
                    value
                };
                // SAFETY: `output` was checked non-null in `prepare_effect_checkpoint` and is writable.
                unsafe {
                    output.write(resolved);
                }
            }
            status
        }
        _ => STATUS_CANCELLED,
    }
}

pub(super) unsafe extern "C" fn send_self_reusable(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> u32 {
    // SAFETY: Invoked via the effect ABI with the active reusable fiber's valid `ScalarContext`.
    let context = unsafe { &mut *context };
    if output.is_null() {
        return wings_abi::STATUS_INVALID_CONTROL;
    }
    // SAFETY: `request` is either null or points to a valid `EffectRequest` from compiled code.
    if let Some(request) = unsafe { request.as_ref() } {
        let (inline, budget) = {
            // SAFETY: `context.data` points to the reusable fiber's stack-pinned `ReusableControl`.
            let control = unsafe { &*context.data.cast::<ReusableControl<'_>>() };
            (control.inline, control.budget)
        };
        if let Some(inline) = inline {
            // SAFETY: `context`, `request`, and non-null `output` satisfy the effect ABI contract.
            let status = unsafe { inline.try_effect(context, request, output, budget, false) };
            if let Some(status) = status {
                return status;
            }
        }
    }
    let inline = {
        // SAFETY: `context.data` points to the reusable fiber's stack-pinned `ReusableControl`.
        let control = unsafe { &*context.data.cast::<ReusableControl<'_>>() };
        control.inline
    };
    // SAFETY: `context`, `request`, and `output` come from the effect ABI call.
    let checkpoint =
        match unsafe { prepare_effect_checkpoint(context, request, output, inline, None) } {
            Ok(checkpoint) => checkpoint,
            Err(status) => return status,
        };
    // SAFETY: `context.data` points to the reusable fiber's stack-pinned `ReusableControl`.
    let control = unsafe { &*context.data.cast::<ReusableControl<'_>>() };
    match control.yielder.suspend(FiberEvent::Suspended(checkpoint)) {
        FiberCommand::Effect(status, value, host_bytes, steps) => {
            context.slice_remaining = steps;
            if status == STATUS_OK {
                let resolved = if let Some(bytes) = host_bytes {
                    // SAFETY: `context` holds the active fiber's valid `AotHeap` pointer.
                    match unsafe { crate::aot_heap::allocate_host_bytes(context, &bytes) } {
                        Ok(encoded) => encoded as i64,
                        Err(err_status) => return err_status,
                    }
                } else {
                    value
                };
                // SAFETY: `output` was checked non-null above and is writable per the effect ABI.
                unsafe {
                    output.write(resolved);
                }
            }
            status
        }
        _ => STATUS_CANCELLED,
    }
}
