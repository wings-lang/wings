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
        schemas: wings_abi::TypeSchemas::default(),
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
            type_schemas: std::sync::OnceLock::new(),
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
        schemas: wings_abi::TypeSchemas::default(),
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
            type_schemas: std::sync::OnceLock::new(),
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
    let schemas = wings_abi::SchemaSet::new(&records, &list_schemas, &[]);
    let layouts = crate::aot_heap::SharedAotLayouts::build(schemas).unwrap();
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
    let params = vec![("xs".into(), ValueType::ListRef(0))];
    crate::message_values::validate_message_payload_with_schemas(
        &params,
        &args,
        false,
        true,
        &payload,
        &crate::message_values::BytePayload::default(),
        schemas,
    )
    .unwrap();

    // Wrong schema ([Item] instead of [str]) must be rejected cleanly.
    let wrong_params = vec![("xs".into(), ValueType::ListRef(1))];
    assert!(
        crate::message_values::validate_message_payload_with_schemas(
            &wrong_params,
            &args,
            false,
            true,
            &payload,
            &crate::message_values::BytePayload::default(),
            schemas,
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

#[test]
fn nonzero_int_list_record_fields_nested_lists_and_gc_roots_roundtrip() {
    let [runtime, _tenant, account] = accounts();
    let baseline = runtime.used();
    let type_schemas = Arc::new(wings_abi::TypeSchemas {
        records: vec![wings_abi::RecordSchema {
            name: "Bundle".into(),
            fields: vec![
                ("ints".into(), ValueType::ListRef(1)),
                ("nested".into(), ValueType::ListRef(2)),
            ],
        }],
        lists: vec![ValueType::StringRef, ValueType::Int, ValueType::ListRef(1)],
        maps: Vec::new(),
    });
    let schemas = (*type_schemas).as_ref();
    let layouts = crate::aot_heap::SharedAotLayouts::build(schemas).unwrap();
    let mut sender_heap =
        crate::aot_heap::AotHeap::new_with_shared_layouts(&account, 64, &layouts).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = ScalarContext {
        control: &flag,
        remaining_steps: 8192,
        slice_remaining: 8192,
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
    assert_eq!(
        // SAFETY: `ctx` holds a live unaliased `sender_heap` pointer and valid `control` flag.
        unsafe { crate::aot_heap::heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut empty_ref) },
        STATUS_OK
    );
    let mut int_list = empty_ref;
    for value in [99u64, 42u64] {
        assert_eq!(
            // SAFETY: `ctx` is valid and `int_list` holds a live list handle.
            unsafe {
                crate::aot_heap::heap_call(
                    &mut ctx,
                    wings_abi::HEAP_PREPEND_INT,
                    value,
                    &mut int_list,
                )
            },
            STATUS_OK
        );
    }
    let mut nested_list = empty_ref;
    assert_eq!(
        // SAFETY: `ctx` is valid, `int_list` is a live `[int]` handle, and `nested_list` is the tail.
        unsafe {
            crate::aot_heap::heap_call(&mut ctx, HEAP_PREPEND_REF, int_list, &mut nested_list)
        },
        STATUS_OK
    );

    // Root both `int_list` (`ListRef(1)`) and `nested_list` (`ListRef(2)`) across GC.
    let gc_roots = [int_list, nested_list];
    let gc_frame = wings_abi::ShadowFrame {
        previous: std::ptr::null(),
        slots: gc_roots.as_ptr(),
        count: 2,
    };
    ctx.roots = &gc_frame;
    let mut dummy = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is valid with `gc_frame` pinning `int_list` and `nested_list`.
        unsafe { crate::aot_heap::heap_call(&mut ctx, wings_abi::HEAP_COLLECT, 0, &mut dummy) },
        STATUS_OK
    );

    // Build `Bundle { ints: ListRef(1), nested: ListRef(2) }` and export as `RecordReply`.
    let rec_args = [0u64, int_list, nested_list];
    let mut bundle_ref = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is valid with live `gc_frame`; `rec_args` matches `Bundle` schema 0.
        unsafe {
            crate::aot_heap::heap_call(
                &mut ctx,
                wings_abi::HEAP_RECORD_NEW,
                rec_args.as_ptr() as u64,
                &mut bundle_ref,
            )
        },
        STATUS_OK
    );
    let rec_roots = [bundle_ref, int_list, nested_list];
    let rec_frame = wings_abi::ShadowFrame {
        previous: std::ptr::null(),
        slots: rec_roots.as_ptr(),
        count: 3,
    };
    ctx.roots = &rec_frame;
    // SAFETY: `ctx` is valid and `bundle_ref` is rooted in `rec_frame`.
    let reply = unsafe {
        crate::aot_heap::export_record_reply(
            &mut ctx,
            bundle_ref as i64,
            0,
            Arc::clone(&type_schemas),
        )
    }
    .unwrap();
    assert_eq!(reply, reply.clone());
    assert_eq!(
        reply.values().next(),
        Some(MessageValue::IntList(&[42, 99]))
    );
    let completion = RecordReply::completion(Some(&reply), 0, schemas, 7, 0).unwrap();
    assert_eq!(completion.lists.mask, (1 << 2) | (1 << 3));

    // Cross-actor message with `[int]` at non-zero index (`ListRef(1)`) and `[[int]]` (`ListRef(2)`).
    let mut msg_args = [int_list as i64, nested_list as i64];
    // SAFETY: `ctx` is valid with `rec_frame` pinning both list handles.
    let msg_payload =
        unsafe { crate::aot_heap::export_lists(&mut ctx, &mut msg_args, 0b11) }.unwrap();
    ctx.roots = std::ptr::null();
    let params = vec![
        ("nums".into(), ValueType::ListRef(1)),
        ("matrix".into(), ValueType::ListRef(2)),
    ];
    crate::message_values::validate_message_payload_with_schemas(
        &params,
        &msg_args,
        false,
        true,
        &msg_payload,
        &crate::message_values::BytePayload::default(),
        schemas,
    )
    .unwrap();

    // Receiver with different schema indices (`ListRef(0)` = `[int]`, `ListRef(1)` = `[[int]]`).
    let recv_lists = [ValueType::Int, ValueType::ListRef(0)];
    let recv_schemas = wings_abi::SchemaSet::new(&[], &recv_lists, &[]);
    let recv_layouts = crate::aot_heap::SharedAotLayouts::build(recv_schemas).unwrap();
    let mut recv_heap =
        crate::aot_heap::AotHeap::new_with_shared_layouts(&account, 64, &recv_layouts).unwrap();
    let mut recv_ctx = ScalarContext {
        heap_data: std::ptr::from_mut(&mut *recv_heap).cast(),
        fault_stack: wings_abi::FaultStack::default(),
        ..ctx
    };
    let recv_params = vec![
        ("nums".into(), ValueType::ListRef(0)),
        ("matrix".into(), ValueType::ListRef(1)),
    ];
    // SAFETY: `recv_ctx` points to an unaliased `recv_heap` and `msg_payload` matches `recv_params`.
    unsafe {
        crate::aot_heap::import_arguments_typed(
            &mut recv_ctx,
            &mut msg_args,
            &msg_payload,
            &crate::message_values::BytePayload::default(),
            Some(&recv_params),
        )
    }
    .unwrap();
    // SAFETY: `recv_ctx` points to `recv_heap` and `msg_args[0]` is a live `[int]` root.
    let got_ints = unsafe {
        crate::aot_heap::export_typed_list_root(
            &mut recv_ctx,
            msg_args[0],
            wings_abi::STATUS_REPLY_REJECTED,
        )
    }
    .unwrap();
    assert_eq!(
        got_ints,
        crate::message_values::TypedValue::IntList(vec![42, 99])
    );
    // SAFETY: `recv_ctx` points to `recv_heap` and `msg_args[1]` is a live `[[int]]` root.
    let got_nested = unsafe {
        crate::aot_heap::export_typed_list_root(
            &mut recv_ctx,
            msg_args[1],
            wings_abi::STATUS_REPLY_REJECTED,
        )
    }
    .unwrap();
    assert_eq!(
        got_nested,
        crate::message_values::TypedValue::List(vec![crate::message_values::TypedValue::IntList(
            vec![42, 99]
        )])
    );

    drop((completion, reply, msg_payload, sender_heap, recv_heap));
    assert_eq!(runtime.used(), baseline);
}
