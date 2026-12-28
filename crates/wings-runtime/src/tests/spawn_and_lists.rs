use super::*;
use std::time::Instant;
use wings_abi::{
    EFFECT_SPAWN_ACTOR, EFFECT_SPAWN_SELF, EffectRequest, HEAP_EMPTY_INTS, HEAP_PREPEND_REF,
    HEAP_STRING_LITERAL, HandlerKind, STATUS_SPAWN_REJECTED,
};

fn quota() -> Resources {
    Resources {
        bytes: 64 << 20,
        processes: 16,
        messages: 64,
        requests: 32,
    }
}

fn req_reply(mut ticket: IngressRequest) -> i64 {
    match ticket.wait(Duration::from_secs(3)).unwrap().unwrap() {
        RequestOutcome::Reply(val) => val,
        other => panic!("expected scalar reply, got {other:?}"),
    }
}

#[test]
fn parameterized_spawn_initializes_child_state_and_rejects_failed_init_without_leaking_quota() {
    unsafe extern "C" fn child_init(
        _state: i64,
        a0: i64,
        _a1: i64,
        _a2: i64,
        _args: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        if a0 < 0 {
            return wings_abi::STATUS_FAILED;
        }
        // SAFETY: Runtime passes a valid mutable `ScalarContext` for this initializer invocation.
        unsafe {
            (*context).output = ScalarOutput {
                state: a0 * 10,
                reply: 0,
            }
        };
        STATUS_OK
    }

    unsafe extern "C" fn child_read(
        state: i64,
        _a0: i64,
        _a1: i64,
        _a2: i64,
        _args: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime passes a valid mutable `ScalarContext` for this handler invocation.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: state,
            }
        };
        STATUS_OK
    }

    unsafe extern "C" fn parent_spawn(
        state: i64,
        a0: i64,
        _a1: i64,
        _a2: i64,
        _args: *const i64,
        context: *mut ScalarContext,
    ) -> u32 {
        // SAFETY: Runtime passes a valid `ScalarContext`; read `effect_call` without holding `&mut`.
        let Some(effect_call) = (unsafe { (*context).effect_call }) else {
            return STATUS_INVALID_CONTROL;
        };
        let args = [a0];
        let request = EffectRequest {
            operation: EFFECT_SPAWN_ACTOR,
            handler: 0,
            target: 0,
            arguments: args.as_ptr(),
            count: 1,
            context_count: 0,
            callback: 0,
            timeout_ms: 0,
            list_mask: 0,
            bytes_mask: 0,
            string_mask: 0,
        };
        let mut child_pid = 0i64;
        // SAFETY: `context` is valid and unaliased; `args`, `request`, and `child_pid` outlive the call.
        let status = unsafe { effect_call(context, &request, &mut child_pid) };
        if status != STATUS_OK {
            return status;
        }
        // SAFETY: `context` is exclusively owned by this invocation for writing its output.
        unsafe {
            (*context).output = ScalarOutput {
                state,
                reply: child_pid,
            };
        }
        STATUS_OK
    }

    let runtime = ResourceAccount::runtime(quota());
    let tenant = runtime.tenant_accounted(quota()).unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 1,
            capacity: 8,
            requests: 4,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();

    let child_manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "Child".into(),
        state: ValueType::Int,
        init_parameters: vec![("seed".into(), ValueType::Int)],
        init_source_parameters: None,
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Read".into(),
            kind: HandlerKind::Request,
            parameters: vec![],
            reply: Some(ValueType::Int),
            source_parameters: None,
            context: vec![],
            completion: None,
        }],
        records: vec![],
        list_schemas: vec![],
        map_schemas: Vec::new(),
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    child_manifest.validate().unwrap();
    let child_mod = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest: child_manifest,
            initializer: child_init,
            entries: vec![child_read as ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };

    let parent_manifest = Manifest {
        format: FORMAT_VERSION,
        abi: SCALAR_ABI_VERSION,
        target: wings_abi::host_target().unwrap().into(),
        process: "Parent".into(),
        state: ValueType::Int,
        init_parameters: vec![],
        init_source_parameters: None,
        handlers: vec![Handler {
            public: true,
            source_line: None,
            name: "Make".into(),
            kind: HandlerKind::Request,
            parameters: vec![("seed".into(), ValueType::Int)],
            reply: Some(ValueType::Pid),
            source_parameters: None,
            context: vec![],
            completion: None,
        }],
        records: vec![],
        list_schemas: vec![],
        map_schemas: Vec::new(),
        uses_heap: false,
        capabilities: vec![],
        supervisor: None,
        functions: Vec::new(),
    };
    parent_manifest.validate().unwrap();
    let parent_mod = ScalarModule {
        inner: Arc::new(ModuleData {
            routes: Default::default(),
            manifest: parent_manifest,
            initializer: initialize,
            entries: vec![parent_spawn as ScalarEntry].into_boxed_slice(),
            direct_entries: Box::new([]),
            direct_meta: Box::new([]),
            aot_layouts: std::sync::OnceLock::new(),
            record_schemas: std::sync::OnceLock::new(),
            _image: None,
            lease: None,
        }),
    };

    handle
        .register_modules(&[child_mod.clone(), parent_mod.clone()])
        .unwrap();
    let parent_pid = handle.spawn(&parent_mod, quota()).unwrap();
    let make = parent_mod.handler("Make").unwrap();
    let read = child_mod.handler("Read").unwrap();

    // Valid parameterized spawn succeeds and initializes child state from arg.
    let ticket = handle
        .request(parent_pid, &make, &[7], 128, Duration::from_secs(2))
        .unwrap();
    let child_cap = req_reply(ticket);
    assert!(child_cap > 0);
    let child_pid = parent_pid.decode_peer(child_cap).unwrap();
    let r_ticket = handle
        .request(child_pid, &read, &[], 64, Duration::from_secs(2))
        .unwrap();
    assert_eq!(req_reply(r_ticket), 70);

    // Failed child initializer must not publish a PID and must refund all child quotas.
    let used_before = tenant.used();
    let bad_parent = handle.spawn(&parent_mod, quota()).unwrap();
    let mut fail_ticket = handle
        .request(bad_parent, &make, &[-1], 128, Duration::from_secs(2))
        .unwrap();
    assert_eq!(
        fail_ticket.wait(Duration::from_secs(2)).unwrap().unwrap(),
        RequestOutcome::Failed
    );
    let deadline = Instant::now() + Duration::from_secs(2);
    while handle.snapshot(bad_parent).is_ok() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(tenant.used().processes, used_before.processes);

    drop(scheduler);
    let _ = (EFFECT_SPAWN_SELF, STATUS_SPAWN_REJECTED);
}

#[test]
fn typed_list_cross_actor_transfer_and_limits_validate_and_refund() {
    let [runtime, _tenant, account] = accounts();
    let baseline = runtime.used();
    let records = vec![wings_abi::RecordSchema {
        name: "Item".into(),
        fields: vec![("label".into(), ValueType::StringRef)],
    }];
    let list_schemas = vec![ValueType::StringRef, ValueType::RecordRef(0)];
    let layouts = crate::aot_heap::SharedAotLayouts::build(&records, &list_schemas).unwrap();
    let mut sender_heap =
        crate::aot_heap::AotHeap::new_with_shared_layouts(&account, 64, &layouts).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = ScalarContext {
        control: &flag,
        remaining_steps: 4096,
        slice_remaining: 4096,
        slow_path: None,
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: Some(crate::aot_heap::heap_call),
        heap_data: std::ptr::from_mut(&mut *sender_heap).cast(),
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

    let mut empty_ref = 0u64;
    // SAFETY: `ctx` holds a live unaliased `sender_heap` pointer and valid `control` flag.
    let status =
        unsafe { crate::aot_heap::heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut empty_ref) };
    assert_eq!(status, STATUS_OK);
    let text = "hello-typed-list";
    let str_args = [text.as_ptr() as usize as i64, text.len() as i64, 0];
    let mut str_ref = 0u64;
    // SAFETY: `ctx` is valid and `str_args` points to live UTF-8 bytes in `text`.
    let status = unsafe {
        crate::aot_heap::heap_call(
            &mut ctx,
            HEAP_STRING_LITERAL,
            str_args.as_ptr() as usize as u64,
            &mut str_ref,
        )
    };
    assert_eq!(status, STATUS_OK);
    let mut list_ref = empty_ref;
    // SAFETY: `ctx` is valid, `str_ref` is a live handle, and `list_ref` holds the tail handle.
    let status =
        unsafe { crate::aot_heap::heap_call(&mut ctx, HEAP_PREPEND_REF, str_ref, &mut list_ref) };
    assert_eq!(status, STATUS_OK);

    let mut args = [list_ref as i64];
    // SAFETY: `ctx` points to `sender_heap`, and bit 0 of `mask = 1` selects `args[0]`.
    let payload = unsafe { crate::aot_heap::export_lists(&mut ctx, &mut args, 1) }.unwrap();
    let params = vec![("xs".into(), ValueType::TypedListRef(0))];
    crate::message_values::validate_message_payload_with_schemas(
        &params,
        &args,
        false,
        true,
        &payload,
        &crate::message_values::BytePayload::default(),
        &records,
        &list_schemas,
        &[],
    )
    .unwrap();

    // Wrong schema ([Item] instead of [str]) must be rejected cleanly.
    let wrong_params = vec![("xs".into(), ValueType::TypedListRef(1))];
    assert!(
        crate::message_values::validate_message_payload_with_schemas(
            &wrong_params,
            &args,
            false,
            true,
            &payload,
            &crate::message_values::BytePayload::default(),
            &records,
            &list_schemas,
            &[],
        )
        .is_err()
    );

    // Import into a separate receiver heap.
    let mut recv_heap =
        crate::aot_heap::AotHeap::new_with_shared_layouts(&account, 64, &layouts).unwrap();
    let mut recv_ctx = ScalarContext {
        heap_data: std::ptr::from_mut(&mut *recv_heap).cast(),
        fault_stack: wings_abi::FaultStack::default(),
        ..ctx
    };
    // SAFETY: `recv_ctx` points to an unaliased `recv_heap` and `payload` matches `params`.
    unsafe {
        crate::aot_heap::import_arguments_typed(
            &mut recv_ctx,
            &mut args,
            &payload,
            &crate::message_values::BytePayload::default(),
            Some(&params),
        )
    }
    .unwrap();
    // SAFETY: `recv_ctx` points to `recv_heap` and `args[0]` holds the imported typed-list root.
    let exported_back = unsafe {
        crate::aot_heap::export_typed_list_root(
            &mut recv_ctx,
            args[0],
            wings_abi::STATUS_REPLY_REJECTED,
        )
    }
    .unwrap();
    assert_eq!(
        exported_back,
        crate::message_values::TypedValue::List(vec![crate::message_values::TypedValue::Buffer(
            crate::message_values::TypedBuffer::String("hello-typed-list".into())
        )])
    );
    drop((payload, sender_heap, recv_heap));
    assert_eq!(runtime.used(), baseline);
}
