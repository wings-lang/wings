use super::*;

pub(super) static DIRECT_NEVER_YIELD: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

pub(super) unsafe extern "C" fn direct_unexpected_slow(context: *mut ScalarContext) -> u32 {
    // SAFETY: Invoked via the direct-call slow-path ABI with a valid `ScalarContext`
    // whose `control` points to the live cancellation `AtomicU32`.
    let (context, flags) = unsafe {
        let context = &mut *context;
        let flags = (&*context.control).load(Ordering::Acquire);
        (context, flags)
    };
    if (flags & wings_abi::CONTROL_CANCELLED) != 0 {
        return STATUS_CANCELLED;
    }
    if context.remaining_steps == 0 {
        return wings_abi::STATUS_BUDGET_EXHAUSTED;
    }
    wings_abi::STATUS_INVALID_CONTROL
}

pub(super) unsafe extern "C" fn direct_inline_effect(
    context: *mut ScalarContext,
    request: *const wings_abi::EffectRequest,
    output: *mut i64,
) -> u32 {
    // SAFETY: Invoked via the direct-call effect ABI with a valid `ScalarContext`.
    let context = unsafe { &mut *context };
    let target_ptr = context.data.cast::<crate::scheduler::EffectSendTarget>();
    if target_ptr.is_null() || request.is_null() || output.is_null() {
        return wings_abi::STATUS_INVALID_CONTROL;
    }
    // SAFETY: Non-null `target_ptr` points to the caller's live `EffectSendTarget`,
    // and `request`/`output` are valid effect ABI pointers for this synchronous call.
    unsafe {
        let target = &*target_ptr;
        let request = &*request;
        target.try_effect(context, request, output, context.remaining_steps, true)
    }
    .unwrap_or(wings_abi::STATUS_INVALID_CONTROL)
}

pub(crate) struct DirectBatchContext {
    pub(super) context: ScalarContext,
    pub(super) initialized: bool,
}

impl DirectBatchContext {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            context: ScalarContext {
                control: &DIRECT_NEVER_YIELD,
                remaining_steps: 0,
                slice_remaining: 0,
                slow_path: Some(direct_unexpected_slow),
                data: std::ptr::null_mut(),
                stack_limit: 0,
                roots: std::ptr::null(),
                heap_call: None,
                heap_data: std::ptr::null_mut(),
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
            },
            initialized: false,
        }
    }

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        self.initialized = false;
    }
}
