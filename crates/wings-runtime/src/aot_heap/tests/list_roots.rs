use super::*;

#[test]
fn list_exports_poll_each_node_keep_source_roots_and_reject_stale_layouts() {
    let (runtime, mut heap) = fixture(68);
    let mut tail = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    for value in 0..65 {
        tail = heap
            .heap
            .allocate(
                heap.heap.layout_for_index(1),
                &[RecordValue::Int(value), RecordValue::Ref(tail)],
            )
            .unwrap();
    }
    let nodes = [tail.encoded()];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: nodes.as_ptr(),
        count: 1,
    };
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.roots = &frame;
    let mut arguments = [tail.encoded() as i64];
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with live `frame` rooting `tail`.
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(wings_abi::STATUS_SEND_REJECTED)
    ));
    assert_eq!(arguments[0], tail.encoded() as i64);
    let Some((_, shorter)) = heap.list_node(tail.encoded() as i64).unwrap() else {
        panic!("expected nonempty list")
    };
    let mut arguments = [shorter];
    context.remaining_steps = 65;
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with live `frame` rooting `tail` (and `shorter`).
    let payload = unsafe { export_lists(&mut context, &mut arguments, 1) }.unwrap();
    assert!(payload.valid(&arguments, 1));
    assert_eq!(context.remaining_steps, 0);
    assert_eq!(payload.len(), 64);
    assert_eq!(
        payload.to_vec().as_slice(),
        (0..64i64).rev().collect::<Vec<_>>().as_slice()
    );
    let mut arguments = [shorter];
    context.remaining_steps = 2;
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with live `frame` rooting `tail`.
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(wings_abi::STATUS_BUDGET_EXHAUSTED)
    ));
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        // SAFETY: `context` is bound to `heap` with live `frame` rooting `tail`.
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(wings_abi::STATUS_CANCELLED)
    ));
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    context.remaining_steps = 4096;
    let record = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(9)])
        .unwrap();
    let mut arguments = [record.encoded() as i64];
    context.slice_remaining = 1;
    rebind_heap(&mut context, &mut heap);
    assert!(matches!(
        // SAFETY: `context` is freshly bound to `heap` with live `frame` roots.
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(STATUS_INVALID_ROOT)
    ));
    context.roots = std::ptr::null();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    let mut arguments = [shorter];
    rebind_heap(&mut context, &mut heap);
    assert!(matches!(
        // SAFETY: `context` is freshly bound to `heap` with null roots.
        unsafe { export_lists(&mut context, &mut arguments, 1) },
        Err(STATUS_INVALID_ROOT)
    ));
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn list_imports_root_each_tail_and_prior_mixed_arguments_at_every_checkpoint() {
    let (runtime, mut heap) = fixture(8);
    for _ in 0..8 {
        heap.heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(0)])
            .unwrap();
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 0;
    let payload = ListPayload {
        mask: 0b10101,
        values: {
            let mut v = crate::message_values::ListValues::default();
            v.try_extend(&[i64::MIN, i64::MAX, -7, 9]).unwrap();
            v
        },
        typed: None,
        shared_ints: None,
    };
    let mut arguments = [
        ListPayload::encode(0, 2),
        17,
        ListPayload::encode(2, 2),
        1,
        ListPayload::encode(4, 0),
    ];
    // SAFETY: `context` is bound to `heap` with null roots; `payload` matches `arguments`.
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &payload,
            &BytePayload::default(),
        )
    }
    .unwrap();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(arguments[1], 17);
    assert_eq!(heap.stats().allocated, 7);
    for (index, expected) in [(0, vec![i64::MIN, i64::MAX]), (2, vec![-7, 9]), (4, vec![])] {
        let mut current = arguments[index];
        for value in expected {
            let Some((actual, tail)) = heap.list_node(current).unwrap() else {
                panic!("short list")
            };
            assert_eq!(actual, value);
            current = tail;
        }
        assert_eq!(heap.list_node(current).unwrap(), None);
    }
    heap.clear_incoming();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    let mut arguments = [0; 64];
    let empty_payload = ListPayload {
        mask: u64::MAX,
        ..ListPayload::default()
    };
    context.remaining_steps = 4096;
    context.slow_path = Some(resume_one_step);
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with null roots and 64-element `arguments`.
        unsafe {
            import_arguments(
                &mut context,
                &mut arguments,
                &empty_payload,
                &BytePayload::default(),
            )
        },
        Err(STATUS_HEAP_EXHAUSTED)
    );
    assert_eq!(heap.stats().allocated, 8);
    heap.clear_incoming();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn all_64_empty_list_parameters_have_independent_incoming_roots() {
    let (runtime, mut heap) = fixture(64);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let mut arguments = [0; 64];
    let payload = ListPayload {
        mask: u64::MAX,
        ..ListPayload::default()
    };
    // SAFETY: `context` is bound to `heap` with null roots and 64-element `arguments`.
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &payload,
            &BytePayload::default(),
        )
    }
    .unwrap();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 64);
    for argument in arguments {
        assert_eq!(heap.list_node(argument).unwrap(), None);
    }
    heap.clear_incoming();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn incoming_parameters_survive_gc_before_entry_and_later_parameter_allocation() {
    let (runtime, mut heap) = fixture(3);
    let committed = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(7)])
        .unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        committed.encoded() as i64,
    )
    .unwrap();
    heap.heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(8)])
        .unwrap();
    heap.heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(9)])
        .unwrap();
    let control = std::sync::atomic::AtomicU32::new(0);
    let mut context = ScalarContext {
        control: &control,
        remaining_steps: 128,
        slice_remaining: 128,
        slow_path: None,
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: None,
        heap_data: std::ptr::from_mut(&mut *heap).cast(),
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
    let mut arguments = [0, 0];
    let lists = ListPayload {
        mask: 3,
        ..ListPayload::default()
    };
    // SAFETY: `context` is bound to `heap` with live `control` and null roots; `lists` matches `arguments`.
    unsafe {
        import_arguments(
            &mut context,
            &mut arguments,
            &lists,
            &BytePayload::default(),
        )
    }
    .unwrap();
    assert_eq!(heap.list_node(arguments[0]), Ok(None));
    assert_eq!(heap.list_node(arguments[1]), Ok(None));
    let first = heap.heap.import_reference(arguments[0] as u64).unwrap();
    let second = heap.heap.import_reference(arguments[1] as u64).unwrap();
    *heap.ensure_incoming().unwrap() = std::array::from_fn(|index| {
        if index % 2 == 0 {
            first.encoded()
        } else {
            second.encoded()
        }
    });
    let frame_slots = [arguments[1] as u64; MAX_SHADOW_ROOTS];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: frame_slots.as_ptr(),
        count: frame_slots.len(),
    };
    // SAFETY: `frame` and its `frame_slots` array are live on this stack frame.
    unsafe { heap.collect(&frame) }.unwrap();
    assert_eq!(heap.stats().allocated, 3);
    assert_eq!(heap.list_node(arguments[0]), Ok(None));
    heap.clear_incoming();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.list_node(arguments[0]), Err(STATUS_INVALID_ROOT));
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn typed_state_roots_reject_other_shapes_and_trace_list_tails() {
    let (runtime, mut heap) = fixture(5);
    let empty = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    let tail = heap
        .heap
        .allocate(
            heap.heap.layout_for_index(1),
            &[RecordValue::Int(7), RecordValue::Ref(empty)],
        )
        .unwrap();
    let head = heap
        .heap
        .allocate(
            heap.heap.layout_for_index(1),
            &[RecordValue::Int(11), RecordValue::Ref(tail)],
        )
        .unwrap();
    let record = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(99)])
        .unwrap();
    assert!(heap.commit_list(record.encoded() as i64).is_err());
    assert!(
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), head.encoded() as i64)
            .is_err()
    );
    heap.commit_list(head.encoded() as i64).unwrap();
    let used = runtime.used();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 3);
    assert!(heap.heap.get(record, 0).is_err());
    assert_eq!(heap.heap.get(tail, 0).unwrap(), RecordValue::Int(7));
    heap.commit_list(empty.encoded() as i64).unwrap();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert!(heap.commit_list(head.encoded() as i64).is_err());
    assert_eq!(runtime.used(), used);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
