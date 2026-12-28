use super::*;
use wings_abi::{HEAP_COLLECT, HEAP_RECORD_FIELD, HEAP_RECORD_NEW};

pub(super) unsafe extern "C" fn record_initializer(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let arguments = [0u64, 7];
    let mut reference = 0;
    // SAFETY: Runtime provides a valid `ScalarContext` with `heap_call`; `arguments` matches schema 0.
    let status = unsafe {
        ((*context).heap_call.unwrap())(
            context,
            HEAP_RECORD_NEW,
            arguments.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status == STATUS_OK {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe { ((*context).output).state = reference as i64 };
    }
    status
}

unsafe extern "C" fn invalid_record_initializer(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe { ((*context).output).state = 0 };
    STATUS_OK
}

unsafe extern "C" fn candidate(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let values = [0u64, 99];
    let mut reference = 0;
    // SAFETY: Runtime provides a valid `ScalarContext` with `heap_call`; `values` matches schema 0.
    let status = unsafe {
        ((*context).heap_call.unwrap())(
            context,
            HEAP_RECORD_NEW,
            values.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status == STATUS_OK {
        // SAFETY: `context` is writable and `arguments` has 1 element for the `"Bump"` handler.
        unsafe {
            (*context).output = ScalarOutput {
                state: reference as i64,
                reply: *arguments,
            }
        };
    }
    status
}

unsafe extern "C" fn stale_candidate(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Forwards the runtime-provided ABI arguments and `ScalarContext` directly.
    let status = unsafe { candidate(state, a0, a1, a2, arguments, context) };
    if status != STATUS_OK {
        return status;
    }
    let mut ignored = 0;
    // SAFETY: `context` is valid with `heap_call` set and `ignored` is a writable output slot.
    unsafe { ((*context).heap_call.unwrap())(context, HEAP_COLLECT, 0, &mut ignored) }
}

unsafe extern "C" fn failed_candidate(
    state: i64,
    a0: i64,
    a1: i64,
    a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Forwards the runtime-provided ABI arguments and `ScalarContext` directly.
    let status = unsafe { candidate(state, a0, a1, a2, arguments, context) };
    if status == STATUS_OK {
        STATUS_DIVISION_BY_ZERO
    } else {
        status
    }
}

pub(super) fn box_schema() -> Vec<wings_abi::RecordSchema> {
    vec![wings_abi::RecordSchema {
        name: "Box".into(),
        fields: vec![("value".into(), ValueType::Int)],
    }]
}

fn record_module(entry: ScalarEntry) -> ScalarModule {
    let mut module = module();
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.schemas.records = box_schema();
    data.manifest.state = ValueType::RecordRef(0);
    data.manifest.handlers[1].reply = Some(ValueType::Bool);
    data.initializer = record_initializer;
    data.entries[1] = entry;
    module
}

#[test]
fn record_state_provisions_heap_automatically_for_process_accounted_pools() {
    // The default pool is unaccounted: heaps must be admitted through a
    // process account, so instantiation fails before entering the initializer.
    let module = record_module(candidate);
    assert!(
        module
            .instantiate()
            .err()
            .unwrap()
            .contains("accounted heap")
    );
    // Process-accounted pools auto-provision the bounded default heap instead
    // of failing: record state must never execute heapless.
    let [runtime, tenant, account] = accounts();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let mut process = module.instantiate_in_pool(&bound).unwrap();
    assert!(process.heap.is_some());
    assert!(process.invoke("Bump", &[1]).unwrap().is_some());
    drop((process, module));
    assert_eq!(pool.stats().active, 0);
    drop((bound, pool));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn invalid_initializer_record_releases_heap_and_stack_reservations() {
    let [runtime, tenant, account] = accounts();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = runtime.used();
    let mut module = record_module(candidate);
    Arc::get_mut(&mut module.inner).unwrap().initializer = invalid_record_initializer;
    assert!(
        module
            .instantiate_with_heap(&bound, &account, 2)
            .err()
            .unwrap()
            .contains("invalid named record state")
    );
    assert_eq!(runtime.used(), baseline);
    assert_eq!(pool.stats().active, 0);
    drop((bound, pool));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn invalid_reply_stale_state_and_managed_failures_never_replace_committed_root() {
    let [runtime, tenant, account] = accounts();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = runtime.used();
    for (entry, reply, expected) in [
        (candidate as ScalarEntry, 2, "invalid scalar state or reply"),
        (
            stale_candidate as ScalarEntry,
            0,
            "invalid named record state",
        ),
        (failed_candidate as ScalarEntry, 0, "division by zero"),
    ] {
        let module = record_module(entry);
        let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
        let committed = process.state;
        assert!(
            process
                .invoke("Bump", &[reply])
                .unwrap_err()
                .contains(expected)
        );
        assert!(process.failed);
        assert_eq!(process.state, committed);
        let heap = process.heap.as_mut().unwrap();
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = ScalarContext {
            heap_slots: std::ptr::null_mut(),
            heap_free_bits: std::ptr::null_mut(),
            heap_capacity: 0,
            heap_free_hint: 0,
            heap_inline_allocs: 0,
            heap_inline_reuses: 0,
            heap_empty_list: 0,
            self_pid: 0,
            effect_call: None,
            control: &flag,
            remaining_steps: 128,
            slice_remaining: 128,
            slow_path: None,
            data: std::ptr::null_mut(),
            stack_limit: 0,
            roots: std::ptr::null(),
            heap_call: Some(crate::aot_heap::heap_call),
            heap_data: std::ptr::from_mut(&mut **heap).cast(),
            output: ScalarOutput::default(),
            fault_stack: wings_abi::FaultStack::default(),
        };
        let arguments = [0u64, committed as u64, 0];
        let mut ignored = 0;
        // SAFETY: `context` holds a live unaliased `heap_data` pointer and valid `control` flag.
        let collect_status =
            unsafe { crate::aot_heap::heap_call(&mut context, HEAP_COLLECT, 0, &mut ignored) };
        assert_eq!(collect_status, STATUS_OK);
        assert_eq!(process.heap_stats().unwrap().allocated, 1);
        // Re-derive `heap_data` after `process.heap_stats()` borrowed `process.heap`.
        context.heap_data = std::ptr::from_mut(&mut **process.heap.as_mut().unwrap()).cast();
        // SAFETY: `context.heap_data` was refreshed from `process.heap` and `arguments` is `[u64; 3]`.
        let field_status = unsafe {
            crate::aot_heap::heap_call(
                &mut context,
                HEAP_RECORD_FIELD,
                arguments.as_ptr() as usize as u64,
                &mut ignored,
            )
        };
        assert_eq!(field_status, STATUS_OK);
        assert_eq!(ignored, 7);
        drop(process);
        assert_eq!(runtime.used(), baseline);
    }
    drop((bound, pool));
    assert_eq!(runtime.used(), Resources::default());
}

unsafe extern "C" fn named_initializer(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    _arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    let arguments = [0u64, 7];
    let mut reference = 0;
    // SAFETY: Runtime provides a valid `ScalarContext` with `heap_call`; `arguments` matches schema 0.
    let status = unsafe {
        ((*context).heap_call.unwrap())(
            context,
            wings_abi::HEAP_RECORD_NEW,
            arguments.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status == STATUS_OK {
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state: reference as i64,
                reply: 0,
            }
        };
    }
    status
}

unsafe extern "C" fn named_candidate(
    _state: i64,
    _a0: i64,
    _a1: i64,
    _a2: i64,
    arguments: *const i64,
    context: *mut wings_abi::ScalarContext,
) -> u32 {
    // SAFETY: Runtime passes a 1-element `arguments` array matching the `"Bump"` manifest signature.
    let mode = unsafe { *arguments };
    let values = [u64::from(mode == 0), 99];
    let mut reference = 0;
    // SAFETY: Runtime provides a valid `ScalarContext` with `heap_call`; `values` has 2 words.
    let status = unsafe {
        ((*context).heap_call.unwrap())(
            context,
            wings_abi::HEAP_RECORD_NEW,
            values.as_ptr() as usize as u64,
            &mut reference,
        )
    };
    if status != STATUS_OK {
        return status;
    }
    // SAFETY: `context` is exclusively owned by this invocation for writing its output.
    unsafe {
        (*context).output = ScalarOutput {
            state: reference as i64,
            reply: i64::from(mode == 2) * 2,
        }
    };
    if mode == 1 {
        STATUS_DIVISION_BY_ZERO
    } else {
        STATUS_OK
    }
}

#[test]
fn named_state_rejects_nominal_mismatch_and_failed_candidates_without_losing_old_root() {
    let [runtime, tenant, account] = accounts();
    let pool = StackPool::new_accounted(&tenant, 1, 0).unwrap();
    let bound = pool.for_process(&account).unwrap();
    let baseline = runtime.used();
    let mut module = record_module(named_candidate);
    let data = Arc::get_mut(&mut module.inner).unwrap();
    data.manifest.schemas.records = ["First", "Second"]
        .map(|name| wings_abi::RecordSchema {
            name: name.into(),
            fields: vec![("value".into(), ValueType::Int)],
        })
        .into();
    data.manifest.state = ValueType::RecordRef(0);
    data.initializer = named_initializer;
    data.manifest.validate().unwrap();
    for (mode, expected) in [
        (0, "invalid named record state"),
        (1, "division by zero"),
        (2, "invalid scalar state or reply"),
    ] {
        let mut process = module.instantiate_with_heap(&bound, &account, 2).unwrap();
        let committed = process.state;
        assert!(
            process
                .invoke("Bump", &[mode])
                .unwrap_err()
                .contains(expected)
        );
        assert_eq!(process.state, committed);
        let heap = process.heap.as_mut().unwrap();
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = ScalarContext {
            heap_slots: std::ptr::null_mut(),
            heap_free_bits: std::ptr::null_mut(),
            heap_capacity: 0,
            heap_free_hint: 0,
            heap_inline_allocs: 0,
            heap_inline_reuses: 0,
            heap_empty_list: 0,
            self_pid: 0,
            effect_call: None,
            control: &flag,
            remaining_steps: 128,
            slice_remaining: 128,
            slow_path: None,
            data: std::ptr::null_mut(),
            stack_limit: 0,
            roots: std::ptr::null(),
            heap_call: Some(crate::aot_heap::heap_call),
            heap_data: std::ptr::from_mut(&mut **heap).cast(),
            output: ScalarOutput::default(),
            fault_stack: wings_abi::FaultStack::default(),
        };
        let arguments = [0u64, committed as u64, 0];
        let mut value = 0;
        // SAFETY: `context` holds a live unaliased `heap_data` pointer and valid `control` flag.
        let collect_status =
            unsafe { crate::aot_heap::heap_call(&mut context, HEAP_COLLECT, 0, &mut value) };
        assert_eq!(collect_status, STATUS_OK);
        assert_eq!(process.heap_stats().unwrap().allocated, 1);
        // Re-derive `heap_data` after `process.heap_stats()` borrowed `process.heap`.
        context.heap_data = std::ptr::from_mut(&mut **process.heap.as_mut().unwrap()).cast();
        // SAFETY: `context.heap_data` was refreshed from `process.heap` and `arguments` is `[u64; 3]`.
        let field_status = unsafe {
            crate::aot_heap::heap_call(
                &mut context,
                wings_abi::HEAP_RECORD_FIELD,
                arguments.as_ptr() as usize as u64,
                &mut value,
            )
        };
        assert_eq!(field_status, STATUS_OK);
        assert_eq!(value, 7);
        drop(process);
        assert_eq!(runtime.used(), baseline);
    }
}
