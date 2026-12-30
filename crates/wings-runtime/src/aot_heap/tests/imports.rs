use super::*;
use crate::message_values::MAX_MESSAGE_BYTES;

#[test]
fn string_exports_retain_types_and_enforce_combined_limits_and_cleanup() {
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let text = "😀".repeat(16384);
    // SAFETY: `context` is bound to `heap` with live `flag`; `text` bytes stay live for the call.
    let (status, source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [text.as_ptr() as usize as i64, text.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::StringRef, source as i64)
        .unwrap();
    let baseline = runtime.used();
    rebind_heap(&mut context, &mut heap);
    assert!(matches!(
        // SAFETY: `context` is freshly bound to `heap` with null roots and `source` committed.
        unsafe { export_buffers(&mut context, &mut [source as i64], 1, 0) },
        Err(STATUS_INVALID_ROOT)
    ));
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with null roots; overlapping masks fail validation.
        unsafe { export_buffers(&mut context, &mut [source as i64], 1, 1) },
        Err(STATUS_INVALID_CONTROL)
    ));
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with null roots; out-of-range mask fails validation.
        unsafe { export_buffers(&mut context, &mut [source as i64], 0, 2) },
        Err(STATUS_INVALID_CONTROL)
    ));
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with null roots; 2x64KiB exceeds message byte limit.
        unsafe { export_buffers(&mut context, &mut [source as i64; 2], 0, 3) },
        Err(wings_abi::STATUS_SEND_REJECTED)
    ));
    for steps in [0, 1, 128, 256] {
        context.remaining_steps = steps;
        assert!(matches!(
            // SAFETY: `context` is bound to `heap` with live `flag` and committed `source`.
            unsafe { export_buffers(&mut context, &mut [source as i64], 0, 1) },
            Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
        ));
        assert_eq!(runtime.used(), baseline);
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with live `flag` and committed `source`.
        unsafe { export_buffers(&mut context, &mut [source as i64], 0, 1) },
        Err(wings_abi::STATUS_CANCELLED)
    ));
    assert_eq!(runtime.used(), baseline);
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    let mut arguments = [source as i64];
    // SAFETY: `context` is bound to `heap` with live `flag` and committed `source`.
    let payload = unsafe { export_buffers(&mut context, &mut arguments, 0, 1) }.unwrap();
    assert_eq!(payload.string_mask, 1);
    assert!(payload.valid(&arguments, 1));
    assert_eq!(payload.as_slice(), text.as_bytes());
    assert_eq!(runtime.used().bytes, baseline.bytes + 65536);
    drop(heap);
    assert_eq!(runtime.used().bytes, 65536);
    drop(payload);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn mixed_string_imports_validate_utf8_and_preserve_incoming_gc_roots() {
    let (runtime, mut heap) = fixture(4);
    for _ in 0..4 {
        heap.heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(0)])
            .unwrap();
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let text = "a".repeat(255) + "中😀\0";
    let mut payload = BytePayload::new(heap.account(), 7, text.len() + 2).unwrap();
    payload.string_mask = 5;
    payload.data.extend_from_slice(text.as_bytes());
    payload.data.extend_from_slice(&[255, 0]);
    let mut arguments = [
        ListPayload::encode(0, text.len()),
        ListPayload::encode(text.len(), 2),
        ListPayload::encode(text.len() + 2, 0),
    ];
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with null roots; `payload` matches `arguments`.
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &ListPayload::default(),
            &payload,
        )
    }
    .unwrap();
    for (index, expected) in [(0, text.as_bytes()), (2, &[][..])] {
        let reference = heap.heap.import_reference(arguments[index] as u64).unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), expected);
        assert!(heap.heap.bytes(reference).is_err());
    }
    let reference = heap.heap.import_reference(arguments[1] as u64).unwrap();
    assert_eq!(heap.heap.bytes(reference).unwrap(), &[255, 0]);
    assert!(heap.heap.string_bytes(reference).is_err());
    heap.clear_incoming();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    let baseline = runtime.used();
    payload.string_mask = 7;
    let mut invalid = [
        ListPayload::encode(0, text.len()),
        ListPayload::encode(text.len(), 2),
        ListPayload::encode(text.len() + 2, 0),
    ];
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with null roots; `payload` spans are in bounds.
        unsafe {
            import_arguments(
                &mut context,
                &mut invalid,
                &ListPayload::default(),
                &payload,
            )
        },
        Err(wings_abi::STATUS_INVALID_STRING)
    );
    heap.clear_incoming();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(runtime.used(), baseline);
    payload.string_mask = 8;
    assert!(!payload.valid(&invalid, 7));
    drop((payload, heap));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn string_import_budget_cancel_and_three_level_admission_roll_back() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    for level in 0..3 {
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&account, 4).unwrap();
        let mut payload = BytePayload::new(&account, 1, 65536).unwrap();
        payload.string_mask = 1;
        payload.data.resize(65536, 97);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let levels = [&runtime, &tenant, &account];
        let guard = levels[level]
            .reserve(Resources {
                bytes: limits.bytes - levels[level].used().bytes - 4,
                ..Resources::default()
            })
            .unwrap();
        let baseline = levels.map(ResourceAccount::used);
        let encoded = ListPayload::encode(0, 65536);
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with null roots; `encoded` spans `payload.data`.
            unsafe {
                import_arguments(
                    &mut context,
                    &mut [encoded],
                    &ListPayload::default(),
                    &payload,
                )
            },
            Err(STATUS_HEAP_EXHAUSTED)
        );
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        drop(guard);
        let baseline = levels.map(ResourceAccount::used);
        for steps in [0, 1, 64, 128, 256, 257] {
            context.remaining_steps = steps;
            assert_eq!(
                // SAFETY: `context` is bound to `heap` with live `flag` and valid `payload`.
                unsafe {
                    import_arguments(
                        &mut context,
                        &mut [encoded],
                        &ListPayload::default(),
                        &payload,
                    )
                },
                Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
            );
            assert_eq!(levels.map(ResourceAccount::used), baseline);
        }
        context.remaining_steps = 4096;
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with live `flag` and valid `payload`.
            unsafe {
                import_arguments(
                    &mut context,
                    &mut [encoded],
                    &ListPayload::default(),
                    &payload,
                )
            },
            Err(wings_abi::STATUS_CANCELLED)
        );
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        flag.store(0, std::sync::atomic::Ordering::SeqCst);
        // SAFETY: `context` is bound to `heap` with live `flag` and valid `payload`.
        unsafe {
            import_arguments(
                &mut context,
                &mut [encoded],
                &ListPayload::default(),
                &payload,
            )
        }
        .unwrap();
        heap.clear_incoming();
        // SAFETY: Null root pointer signals an empty shadow-frame chain.
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        // The incoming-parameter cache and grown root array are lazily charged;
        // idle compaction releases them and refunds their bytes.
        heap.release_idle_caches();
        assert_eq!(levels.map(ResourceAccount::used), baseline);
        drop((payload, heap, account, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn byte_exports_are_independent_accounted_and_bounded_before_publication() {
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, source) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [65536, 201, 0]) };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::BytesRef, source as i64)
        .unwrap();
    let baseline = runtime.used();
    let mut arguments = [source as i64];
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with committed `source`.
    let payload = unsafe { export_bytes(&mut context, &mut arguments, 1) }.unwrap();
    assert!(payload.valid(&arguments, 1));
    assert_eq!(payload.as_slice(), vec![201; MAX_MESSAGE_BYTES].as_slice());
    assert_eq!(
        runtime.used().bytes,
        baseline.bytes + MAX_MESSAGE_BYTES as u64
    );
    let mut arguments = [source as i64, source as i64];
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with committed `source`.
        unsafe { export_bytes(&mut context, &mut arguments, 3) },
        Err(wings_abi::STATUS_SEND_REJECTED)
    ));
    assert_eq!(
        runtime.used().bytes,
        baseline.bytes + MAX_MESSAGE_BYTES as u64
    );
    for steps in [0, 2, 32, 128, 256] {
        context.remaining_steps = steps;
        let mut arguments = [source as i64];
        assert!(matches!(
            // SAFETY: `context` is bound to `heap` with live `flag` and committed `source`.
            unsafe { export_bytes(&mut context, &mut arguments, 1) },
            Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
        ));
        assert_eq!(
            runtime.used().bytes,
            baseline.bytes + MAX_MESSAGE_BYTES as u64
        );
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with live `flag` and committed `source`.
        unsafe { export_bytes(&mut context, &mut [source as i64], 1) },
        Err(wings_abi::STATUS_CANCELLED)
    ));
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    heap.set_committed_ref(None);
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    assert_eq!(payload.as_slice(), vec![201; MAX_MESSAGE_BYTES].as_slice());
    drop(heap);
    assert_eq!(runtime.used().bytes, MAX_MESSAGE_BYTES as u64);
    drop(payload);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn byte_imports_root_mixed_arguments_at_every_copy_and_collection_checkpoint() {
    let (runtime, mut heap) = fixture(6);
    for _ in 0..6 {
        heap.heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(0)])
            .unwrap();
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let mut bytes = BytePayload::new(heap.account(), 0b11001, MAX_MESSAGE_BYTES).unwrap();
    bytes
        .data
        .extend((0..MAX_MESSAGE_BYTES).map(|index| (index % 251) as u8));
    let mut list_values = crate::message_values::ListValues::default();
    list_values.try_extend(&[i64::MIN, i64::MAX]).unwrap();
    let lists = ListPayload {
        mask: 4,
        values: list_values,
        typed: None,
        shared_ints: None,
    };
    let mut arguments = [
        ListPayload::encode(0, 32768),
        17,
        ListPayload::encode(0, 2),
        ListPayload::encode(32768, 32768),
        ListPayload::encode(65536, 0),
    ];
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with null roots; `lists` and `bytes` match `arguments`.
    unsafe { import_arguments(&mut context, &mut arguments, &lists, &bytes) }.unwrap();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 6);
    assert_eq!(arguments[1], 17);
    for (index, expected) in [
        (0, &bytes.data[..32768]),
        (3, &bytes.data[32768..]),
        (4, &bytes.data[0..0]),
    ] {
        let reference = heap.heap.import_reference(arguments[index] as u64).unwrap();
        assert_eq!(heap.heap.bytes(reference).unwrap(), expected);
    }
    let Some((first, tail)) = heap.list_node(arguments[2]).unwrap() else {
        panic!("missing imported list")
    };
    assert_eq!(first, i64::MIN);
    assert_eq!(heap.list_node(tail).unwrap().unwrap().0, i64::MAX);
    heap.clear_incoming();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    assert_eq!(bytes.data.len(), MAX_MESSAGE_BYTES);
    drop((heap, bytes));
    assert_eq!(runtime.used(), Resources::default());
}
