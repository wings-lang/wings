use super::abi::new_coroutine;
use super::*;

pub(crate) fn initialize_with_args(
    module: &ScalarModule,
    pool: &StackPool,
    mut heap: Option<Box<AotHeap>>,
    arguments: &[i64],
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(u32, ScalarOutput, Option<Box<AotHeap>>), String> {
    let _charge = reserve_control(pool)?;
    let bytes_copy = if bytes.is_trivially_empty() {
        BytePayload::default()
    } else {
        let account = heap
            .as_ref()
            .map(|h| h.account().clone())
            .ok_or("heap required for byte init arguments")?;
        let mut data = Vec::new();
        data.try_reserve_exact(bytes.as_slice().len())
            .map_err(|_| "init byte argument allocation failed")?;
        data.extend_from_slice(bytes.as_slice());
        let mut bp = BytePayload::new(&account, bytes.mask, data.len())?;
        bp.string_mask = bytes.string_mask;
        bp.validated_utf8_mask = bytes.validated_utf8_mask;
        bp.data = data;
        bp
    };
    let mut coroutine = new_coroutine(
        abi::CoroutineSpec {
            entry: module.inner.initializer,
            state: 0,
            arguments: InvocationArgs::from_slice(arguments, false)?,
            max_steps: wings_abi::DEFAULT_MAX_STEPS,
            effects_enabled: false,
            lists: lists.clone(),
            bytes: bytes_copy,
            module: Some(module.clone()),
            handler_index: None,
            output_types: [wings_abi::ValueType::Unit; 2],
        },
        &CancellationToken::default(),
        &PreemptionToken::default(),
        pool.acquire()?,
        &mut heap,
    )?;
    match coroutine.resume(ResumeCommand::Run(u64::MAX)) {
        CoroutineResult::Return((status, output, heap, _, _, _, _, _)) => {
            Ok((status, output, heap))
        }
        CoroutineResult::Yield(_) => {
            if !matches!(
                coroutine.resume(ResumeCommand::Cancel),
                CoroutineResult::Return(_)
            ) {
                std::process::abort();
            }
            Err("scalar initializer unexpectedly yielded".into())
        }
    }
}

pub(crate) fn initialize_direct_with_args(
    module: &ScalarModule,
    mut heap: Option<Box<AotHeap>>,
    arguments: &[i64],
    lists: &ListPayload,
    bytes: &BytePayload,
) -> Result<(u32, ScalarOutput, Option<Box<AotHeap>>), String> {
    let stack_limit = crate::native::stack::current_managed_limit()?;
    let mut owned_args = InvocationArgs::from_slice(arguments, true)?;
    let mut context = ScalarContext {
        control: &super::direct::DIRECT_NEVER_YIELD,
        remaining_steps: wings_abi::DEFAULT_MAX_STEPS,
        slice_remaining: u64::MAX,
        slow_path: Some(super::direct::direct_unexpected_slow),
        data: std::ptr::null_mut(),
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
        effect_call: None,
        output: ScalarOutput::default(),
        fault_stack: wings_abi::FaultStack::default(),
    };
    // SAFETY: `context.heap_data` points to `heap` (if `Some`) and `owned_args` matches `init_parameters`.
    let imported = unsafe {
        crate::aot_heap::import_arguments_typed(
            &mut context,
            owned_args.as_mut_slice(),
            lists,
            bytes,
            Some(&module.manifest().init_parameters),
        )
    };
    let status = match imported {
        Ok(()) => {
            // SAFETY: `module.inner.initializer` is a trusted entry point and `context` is valid for this call.
            unsafe {
                AotHeap::sync_to_context_ptr(&mut context);
                let s = wings_abi::call_scalar_entry(
                    module.inner.initializer,
                    0,
                    owned_args.as_mut_slice(),
                    &mut context,
                );
                AotHeap::sync_from_context_ptr(&mut context);
                s
            }
        }
        Err(status) => status,
    };
    if let Some(h) = &mut heap {
        h.clear_incoming();
    }
    let status = if context.roots.is_null() {
        status
    } else {
        wings_abi::STATUS_INVALID_ROOT
    };
    Ok((status, context.output, heap))
}
