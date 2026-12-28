use std::sync::atomic::AtomicU32;

use super::abi::send_self;
use super::*;

#[test]
fn fixed_core_invocation_reservation_covers_owned_payload_and_control() {
    let maximum = std::mem::size_of::<Invocation>()
        + std::mem::size_of::<ExecutionCoroutine>()
        + std::mem::size_of::<Checkpoint>()
        + std::mem::size_of::<ProcessEffect>()
        + std::mem::size_of::<InvocationControl<'_>>()
        + std::mem::size_of::<ListPayload>()
        + std::mem::size_of::<BytePayload>()
        + 64 * std::mem::size_of::<i64>()
        + 2 * crate::control_flag::ControlFlag::UNACCOUNTED_BYTES
        + 256;
    assert!(
        maximum as u64 <= INVOCATION_OVERHEAD,
        "invocation control needs {maximum} bytes"
    );
}

#[test]
fn effect_reference_masks_reject_overlap_missing_heap_and_invalid_bits_before_yield() {
    let cancelled = AtomicU32::new(0);
    let mut context = ScalarContext {
        control: &cancelled,
        remaining_steps: 1,
        slice_remaining: 1,
        slow_path: None,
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
        output: wings_abi::ScalarOutput::default(),
        fault_stack: wings_abi::FaultStack::default(),
    };
    let arguments = [1];
    let mut request = wings_abi::EffectRequest {
        operation: wings_abi::EFFECT_SEND,
        handler: 0,
        target: 0,
        arguments: arguments.as_ptr(),
        count: 1,
        context_count: 0,
        callback: 0,
        timeout_ms: 0,
        list_mask: 2,
        bytes_mask: 0,
        string_mask: 0,
    };
    let mut output = 777;
    assert_eq!(
        // SAFETY: Stack `context`, `request` (1 valid arg), and `output` are valid; rejected before yield.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_CONTROL
    );
    request.list_mask = 0;
    request.bytes_mask = 2;
    assert_eq!(
        // SAFETY: Stack `context`, `request` (1 valid arg), and `output` are valid; rejected before yield.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_CONTROL
    );
    request.bytes_mask = 1;
    assert_eq!(
        // SAFETY: Stack `context` (null `heap_data`), `request`, and `output` are valid; fails validation.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_ROOT
    );
    request.list_mask = 1;
    assert_eq!(
        // SAFETY: Stack `context`, `request` (overlapping masks), and `output` are valid; rejected before yield.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_CONTROL
    );
    request.bytes_mask = 0;
    request.list_mask = 0;
    context.remaining_steps = 8;
    context.slice_remaining = 8;
    request.string_mask = 2;
    assert_eq!(
        // SAFETY: Stack `context`, `request` (out-of-range string bit), and `output` are valid.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_CONTROL
    );
    request.string_mask = 1;
    request.bytes_mask = 1;
    assert_eq!(
        // SAFETY: Stack `context`, `request` (overlapping string/bytes masks), and `output` are valid.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_CONTROL
    );
    request.bytes_mask = 0;
    assert_eq!(
        // SAFETY: Stack `context` (null `heap_data`), `request`, and `output` are valid.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_ROOT
    );
    request.string_mask = 0;
    context.remaining_steps = 8;
    context.slice_remaining = 8;
    request.list_mask = 1;
    assert_eq!(
        // SAFETY: Stack `context` (null `heap_data`), `request`, and `output` are valid.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_ROOT
    );
    let all_arguments = [1; 64];
    request.arguments = all_arguments.as_ptr();
    request.count = 64;
    request.list_mask = u64::MAX;
    assert_eq!(
        // SAFETY: Stack `context`, `request` (`all_arguments` has 64 elements), and `output` are valid.
        unsafe { send_self(&mut context, &request, &mut output) },
        wings_abi::STATUS_INVALID_ROOT
    );
    for operation in [
        wings_abi::EFFECT_SELF_PID,
        wings_abi::EFFECT_CANCEL_REQUEST,
        u32::MAX,
    ] {
        request.operation = operation;
        request.list_mask = u64::MAX;
        assert_eq!(
            // SAFETY: Stack `context`, `request` (64-element arg buffer), and `output` are valid.
            unsafe { send_self(&mut context, &request, &mut output) },
            wings_abi::STATUS_INVALID_CONTROL
        );
    }
    assert_eq!(output, 777);
}

unsafe extern "C" fn resume_runtime_chunk(context: *mut ScalarContext) -> u32 {
    // SAFETY: `runtime_checkpoint` invokes `slow_path` with a valid, exclusive `ScalarContext`.
    let context = unsafe { &mut *context };
    // SAFETY: Test binds `context.control` to a live stack-allocated `AtomicU32`.
    unsafe { &*context.control }.fetch_and(!wings_abi::CONTROL_YIELD_REQUESTED, Ordering::SeqCst);
    context.slice_remaining = 1;
    STATUS_OK
}

#[test]
fn runtime_chunks_recheck_cancellation_budget_and_atomic_yield_before_work() {
    let control = AtomicU32::new(wings_abi::CONTROL_YIELD_REQUESTED);
    let mut context = ScalarContext {
        control: &control,
        remaining_steps: 2,
        slice_remaining: 0,
        slow_path: Some(resume_runtime_chunk),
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
        output: wings_abi::ScalarOutput::default(),
        fault_stack: wings_abi::FaultStack::default(),
    };
    assert_eq!(runtime_checkpoint(&mut context, false), Ok(()));
    assert_eq!(
        (
            context.remaining_steps,
            context.slice_remaining,
            control.load(Ordering::SeqCst)
        ),
        (2, 1, 0)
    );
    assert_eq!(runtime_checkpoint(&mut context, true), Ok(()));
    assert_eq!((context.remaining_steps, context.slice_remaining), (1, 0));
    assert_eq!(runtime_checkpoint(&mut context, true), Ok(()));
    assert_eq!((context.remaining_steps, context.slice_remaining), (0, 0));
    assert_eq!(
        runtime_checkpoint(&mut context, true),
        Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
    );
    control.store(wings_abi::CONTROL_CANCELLED, Ordering::SeqCst);
    assert_eq!(
        runtime_checkpoint(&mut context, true),
        Err(STATUS_CANCELLED)
    );
    control.store(0, Ordering::SeqCst);
    context.remaining_steps = 1;
    context.slow_path = None;
    assert_eq!(
        runtime_checkpoint(&mut context, true),
        Err(wings_abi::STATUS_INVALID_CONTROL)
    );
    context.control = std::ptr::null();
    assert_eq!(
        runtime_checkpoint(&mut context, true),
        Err(wings_abi::STATUS_INVALID_CONTROL)
    );
}

#[test]
fn faults_classify_raw_abi_statuses_without_parsing_error_text() {
    assert_eq!(ExecutionFault::from_status(STATUS_OK), None);
    for (status, fault) in [
        (wings_abi::STATUS_OVERFLOW, ExecutionFault::Overflow),
        (
            wings_abi::STATUS_DIVISION_BY_ZERO,
            ExecutionFault::DivisionByZero,
        ),
        (STATUS_CANCELLED, ExecutionFault::Cancelled),
        (
            wings_abi::STATUS_BUDGET_EXHAUSTED,
            ExecutionFault::BudgetExhausted,
        ),
        (
            wings_abi::STATUS_INVALID_CONTROL,
            ExecutionFault::InvalidControl,
        ),
        (
            wings_abi::STATUS_STACK_EXHAUSTED,
            ExecutionFault::StackExhausted,
        ),
        (
            wings_abi::STATUS_HEAP_EXHAUSTED,
            ExecutionFault::HeapExhausted,
        ),
        (wings_abi::STATUS_INVALID_ROOT, ExecutionFault::InvalidRoot),
        (wings_abi::STATUS_EMPTY_LIST, ExecutionFault::EmptyList),
        (
            wings_abi::STATUS_SEND_REJECTED,
            ExecutionFault::SendRejected,
        ),
        (
            wings_abi::STATUS_SPAWN_REJECTED,
            ExecutionFault::SpawnRejected,
        ),
        (
            wings_abi::STATUS_REQUEST_REJECTED,
            ExecutionFault::RequestRejected,
        ),
        (wings_abi::STATUS_TIMEOUT, ExecutionFault::Timeout),
        (u32::MAX, ExecutionFault::UnknownStatus(u32::MAX)),
    ] {
        assert_eq!(ExecutionFault::from_status(status), Some(fault));
    }
}

#[test]
fn effect_abi_rejects_unknown_opcodes_and_illegal_try_flags_without_panicking() {
    let control = std::sync::atomic::AtomicU32::new(0);
    let mut context = ScalarContext {
        control: &control,
        remaining_steps: 100,
        slice_remaining: 100,
        slow_path: None,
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
    };
    let mut output = 0i64;
    for invalid_op in [
        25,
        25 | wings_abi::EFFECT_TRY_FLAG,
        wings_abi::EFFECT_SELF_PID | wings_abi::EFFECT_TRY_FLAG,
        wings_abi::EFFECT_STOP_SELF | wings_abi::EFFECT_TRY_FLAG,
        wings_abi::EFFECT_HOSTCALL | wings_abi::EFFECT_TRY_FLAG,
        wings_abi::EFFECT_CANCEL_REQUEST | wings_abi::EFFECT_TRY_FLAG,
        wings_abi::EFFECT_DEFER_REPLY | wings_abi::EFFECT_TRY_FLAG,
        wings_abi::EFFECT_COMPLETE_REPLY | wings_abi::EFFECT_TRY_FLAG,
        u32::MAX,
    ] {
        let request = wings_abi::EffectRequest {
            operation: invalid_op,
            handler: 0,
            target: 0,
            arguments: std::ptr::null(),
            count: 0,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        // SAFETY: `context`, `request`, and `output` are valid pointers; `send_self`
        // fails closed in `prepare_effect_checkpoint` before touching `context.data`.
        let status = unsafe { send_self(&mut context, &request, &mut output) };
        assert_eq!(
            status,
            wings_abi::STATUS_INVALID_CONTROL,
            "expected STATUS_INVALID_CONTROL for raw effect op {invalid_op:#x}"
        );
    }
}
