use super::*;

#[test]
fn string_literals_copy_static_data_in_chunks_with_gc_and_distinct_tags() {
    for value in [
        Vec::new(),
        b"literal\0\n".to_vec(),
        [vec![b'a'; 255], "😀中文".as_bytes().to_vec()].concat(),
        "😀".repeat(16384).into_bytes(),
    ] {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let before = runtime.used();
        let arguments = [value.as_ptr() as usize as i64, value.len() as i64, 0];
        // SAFETY: `context` is bound to `heap` with null roots; `value` bytes stay live for the call.
        let (status, reference) =
            unsafe { bytes(&mut context, wings_abi::HEAP_STRING_LITERAL, arguments) };
        assert_eq!(status, STATUS_OK);
        assert_eq!(runtime.used().bytes, before.bytes + value.len() as u64);
        let reference = heap.heap.import_reference(reference).unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), value);
        assert!(heap.heap.bytes(reference).is_err());
        heap.commit_typed(wings_abi::ValueType::StringRef, reference.encoded() as i64)
            .unwrap();
        // SAFETY: Null root pointer signals an empty shadow-frame chain.
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), value);
        heap.set_committed_ref(None);
        // SAFETY: Null root pointer signals an empty shadow-frame chain.
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        assert!(heap.heap.import_reference(reference.encoded()).is_err());
        assert_eq!(runtime.used(), before);
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn string_literal_invalid_input_budget_and_cancel_leave_output_and_charges_unchanged() {
    for value in [
        vec![0xff],
        vec![0xc0, 0xaf],
        vec![0xed, 0xa0, 0x80],
        [vec![b'a'; 255], vec![0xf0, 0x9f]].concat(),
    ] {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let before = runtime.used();
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with null roots; `value` bytes stay live for UTF-8 check.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, value.len() as i64, 0],
                )
            },
            (wings_abi::STATUS_INVALID_STRING, 79)
        );
        assert_eq!(runtime.used(), before);
    }
    let value = vec![b'a'; 65536];
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let before = runtime.used();
    for length in [-1, 65537, i64::MAX] {
        assert_eq!(
            // SAFETY: `context` is bound to `heap`; out-of-range `length` is rejected before reading `value`.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, length, 0],
                )
            },
            (wings_abi::STATUS_INVALID_STRING, 79)
        );
    }
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; null pointer is rejected before dereferencing.
        unsafe { bytes(&mut context, wings_abi::HEAP_STRING_LITERAL, [0, 0, 0]) },
        (wings_abi::STATUS_INVALID_STRING, 79)
    );
    for steps in [0, 1, 64, 128, 255, 256] {
        context.remaining_steps = steps;
        assert_eq!(
            // SAFETY: `context` is bound to `heap`; `value` has 65536 readable bytes for the call.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, 65536, 0],
                )
            },
            (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
        );
        assert_eq!(runtime.used(), before);
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; `value` has 65536 readable bytes for the call.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_LITERAL,
                [value.as_ptr() as usize as i64, 65536, 0],
            )
        },
        (wings_abi::STATUS_CANCELLED, 79)
    );
    assert_eq!(runtime.used(), before);
}

#[test]
fn string_literal_storage_admission_rolls_back_at_all_three_levels() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    for level in 0..3 {
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&account, 4).unwrap();
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let levels = [&runtime, &tenant, &account];
        let charge = levels[level]
            .reserve(Resources {
                bytes: limits.bytes - levels[level].used().bytes - 4,
                ..Resources::default()
            })
            .unwrap();
        let before = levels.map(ResourceAccount::used);
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with null roots; static `b"hello"` has 5 bytes.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [b"hello".as_ptr() as usize as i64, 5, 0],
                )
            },
            (STATUS_HEAP_EXHAUSTED, 79)
        );
        assert_eq!(levels.map(ResourceAccount::used), before);
        drop(charge);
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with null roots; static `b"hello"` has 5 bytes.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [b"hello".as_ptr() as usize as i64, 5, 0],
                )
            }
            .0,
            STATUS_OK
        );
        drop((heap, account, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn string_values_validate_utf8_boundaries_and_copy_independent_storage() {
    use wings_abi::{HEAP_STRING_BYTES, HEAP_STRING_FROM_BYTES, HEAP_STRING_LEN};
    for data in [
        Vec::new(),
        b"hello\0world".to_vec(),
        "中文😀e\u{301}".as_bytes().to_vec(),
        [vec![b'a'; 255], "😀中文".as_bytes().to_vec()].concat(),
        "😀".repeat(16384).into_bytes(),
    ] {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let original = raw_bytes(&mut heap, &data);
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = runtime.used();
        rebind_heap(&mut context, &mut heap);
        // SAFETY: `context` is freshly bound to `heap` with `original` committed.
        let (status, string) = unsafe {
            bytes(
                &mut context,
                HEAP_STRING_FROM_BYTES,
                [original as i64, 0, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        assert_eq!(runtime.used().bytes, baseline.bytes + data.len() as u64);
        let reference = heap.heap.import_reference(string).unwrap();
        assert_eq!(heap.heap.string_bytes(reference).unwrap(), data);
        assert!(heap.heap.bytes(reference).is_err());
        assert!(heap.heap.get(reference, 0).is_err());
        assert!(
            heap.commit_typed(wings_abi::ValueType::BytesRef, string as i64)
                .is_err()
        );
        heap.commit_typed(wings_abi::ValueType::StringRef, string as i64)
            .unwrap();
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with `string` committed.
            unsafe { bytes(&mut context, HEAP_STRING_LEN, [string as i64, 0, 0]) },
            (
                STATUS_OK,
                std::str::from_utf8(&data).unwrap().chars().count() as u64
            )
        );
        // SAFETY: `context` is bound to `heap` with `string` committed.
        let (status, copy) =
            unsafe { bytes(&mut context, HEAP_STRING_BYTES, [string as i64, 0, 0]) };
        assert_eq!(status, STATUS_OK);
        let copy = heap.heap.import_reference(copy).unwrap();
        assert_eq!(heap.heap.bytes(copy).unwrap(), data);
        assert!(heap.heap.string_bytes(copy).is_err());
        assert!(
            heap.commit_typed(wings_abi::ValueType::StringRef, copy.encoded() as i64)
                .is_err()
        );
        assert!(heap.stats().collections > 0);
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn string_values_reject_invalid_utf8_wrong_tags_and_stale_references() {
    use wings_abi::{
        HEAP_STRING_BYTES, HEAP_STRING_FROM_BYTES, HEAP_STRING_LEN, STATUS_INVALID_STRING,
    };
    for data in [
        vec![0x80],
        vec![0xc0, 0xaf],
        vec![0xed, 0xa0, 0x80],
        vec![0xf4, 0x90, 0x80, 0x80],
        vec![0xe4, 0xb8],
        [vec![b'a'; 255], vec![0xe4, 0xb8]].concat(),
        [vec![b'a'; 256], vec![0xff]].concat(),
    ] {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        let original = raw_bytes(&mut heap, &data);
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = runtime.used();
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with `original` committed.
            unsafe {
                bytes(
                    &mut context,
                    HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            },
            (STATUS_INVALID_STRING, 79)
        );
        for operation in [HEAP_STRING_BYTES, HEAP_STRING_LEN] {
            assert_eq!(
                // SAFETY: `context` is bound to `heap` with `original` committed; wrong tag fails validation.
                unsafe { bytes(&mut context, operation, [original as i64, 0, 0]) },
                (STATUS_INVALID_ROOT, 79)
            );
        }
        assert_eq!(runtime.used(), baseline);
        heap.set_committed_ref(None);
        // SAFETY: Null root pointer signals an empty shadow-frame chain.
        unsafe { heap.collect(std::ptr::null()) }.unwrap();
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with null roots; stale handle fails validation.
            unsafe {
                bytes(
                    &mut context,
                    HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            },
            (STATUS_INVALID_ROOT, 79)
        );
    }
}

#[test]
fn string_concatenation_keeps_both_roots_at_gc_checkpoints_and_enforces_limit() {
    use wings_abi::{
        HEAP_CONCAT_STRINGS, HEAP_STRING_FROM_BYTES, HEAP_STRING_LEN, STATUS_INVALID_STRING,
    };
    let (runtime, mut heap) = fixture(8);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let original = raw_bytes(&mut heap, &vec![b'a'; 32768]);
    heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
        .unwrap();
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with `original` committed.
    let (status, string) = unsafe {
        bytes(
            &mut context,
            HEAP_STRING_FROM_BYTES,
            [original as i64, 0, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::StringRef, string as i64)
        .unwrap();
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with `string` committed.
    let (status, doubled) = unsafe {
        bytes(
            &mut context,
            HEAP_CONCAT_STRINGS,
            [string as i64, string as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let roots = [string, doubled];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: roots.len(),
    };
    context.roots = &frame;
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with `doubled` rooted in `frame`.
        unsafe { bytes(&mut context, HEAP_STRING_LEN, [doubled as i64, 0, 0]) },
        (STATUS_OK, 65536)
    );
    let before = runtime.used();
    // 64 KiB + 32 KiB = 96 KiB now succeeds under the 4 MiB runtime ceiling.
    // SAFETY: `context` is bound to `heap` with `doubled` and `string` rooted in `frame`.
    let (status, tripled) = unsafe {
        bytes(
            &mut context,
            HEAP_CONCAT_STRINGS,
            [doubled as i64, string as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    assert_eq!(
        // SAFETY: `tripled` is a live string reference on `heap`.
        unsafe { bytes(&mut context, HEAP_STRING_LEN, [tripled as i64, 0, 0]) },
        (STATUS_OK, 98304)
    );
    assert_eq!(
        heap.heap
            .string_bytes(heap.heap.import_reference(doubled).unwrap())
            .unwrap(),
        vec![b'a'; 65536]
    );
    let _ = before;
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());

    // Verify 2 MiB + 2 MiB == exact 4 MiB succeeds, while 4 MiB + 1 byte is rejected cleanly.
    let limits = Resources {
        bytes: 16 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 16).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx4m = super::context(&mut heap, &flag);
    ctx4m.slow_path = Some(resume_one_step);
    ctx4m.remaining_steps = 1_000_000;
    let half_len = crate::heap::MAX_BYTES / 2;
    let half_bytes = raw_bytes(&mut heap, &vec![b'a'; half_len]);
    let one_bytes = raw_bytes(&mut heap, b"z");
    let roots0 = [half_bytes, one_bytes];
    let frame0 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots0.as_ptr(),
        count: roots0.len(),
    };
    ctx4m.roots = &frame0;
    rebind_heap(&mut ctx4m, &mut heap);
    // SAFETY: `half_bytes` and `one_bytes` are rooted in `frame0`.
    let (st, half_str) = unsafe {
        bytes(
            &mut ctx4m,
            HEAP_STRING_FROM_BYTES,
            [half_bytes as i64, 0, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    // SAFETY: `one_bytes` is rooted in `frame0`.
    let (st, one_str) =
        unsafe { bytes(&mut ctx4m, HEAP_STRING_FROM_BYTES, [one_bytes as i64, 0, 0]) };
    assert_eq!(st, STATUS_OK);
    let roots1 = [half_str, one_str, 0];
    let frame1 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots1.as_ptr(),
        count: 2,
    };
    ctx4m.roots = &frame1;
    // SAFETY: `half_str` is rooted in `frame1`.
    let (st, exact_4m) = unsafe {
        bytes(
            &mut ctx4m,
            HEAP_CONCAT_STRINGS,
            [half_str as i64, half_str as i64, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    let roots2 = [half_str, one_str, exact_4m];
    let frame2 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots2.as_ptr(),
        count: roots2.len(),
    };
    ctx4m.roots = &frame2;
    assert_eq!(
        // SAFETY: `exact_4m` is rooted in `frame2`.
        unsafe { bytes(&mut ctx4m, HEAP_STRING_LEN, [exact_4m as i64, 0, 0]) },
        (STATUS_OK, crate::heap::MAX_BYTES as u64)
    );
    let before_over = runtime.used();
    assert_eq!(
        // SAFETY: `exact_4m` and `one_str` are rooted in `frame2`.
        unsafe {
            bytes(
                &mut ctx4m,
                HEAP_CONCAT_STRINGS,
                [exact_4m as i64, one_str as i64, 0],
            )
        },
        (STATUS_INVALID_STRING, 79)
    );
    assert_eq!(runtime.used(), before_over);
    // In-place concat with right_len > 512 enforces admission and refunds temp copy.
    ctx4m.remaining_steps = 1_000_000;
    // SAFETY: `ctx4m` is bound to `heap` with live `flag`.
    let (st, base_1m_bytes) = unsafe {
        bytes(
            &mut ctx4m,
            wings_abi::HEAP_FILL_BYTES,
            [1 << 20, b'x' as i64, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    let roots3 = [base_1m_bytes, half_str, one_str];
    let frame3 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots3.as_ptr(),
        count: roots3.len(),
    };
    ctx4m.roots = &frame3;
    // SAFETY: `base_1m_bytes` is rooted in `frame3`.
    let (st, base_1m) = unsafe {
        bytes(
            &mut ctx4m,
            HEAP_STRING_FROM_BYTES,
            [base_1m_bytes as i64, 0, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    let roots4 = [base_1m, half_str];
    let frame4 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots4.as_ptr(),
        count: roots4.len(),
    };
    ctx4m.roots = &frame4;
    // SAFETY: `base_1m` and `half_str` are rooted in `frame4`.
    let (st, appended) = unsafe {
        bytes(
            &mut ctx4m,
            HEAP_CONCAT_STRINGS | wings_abi::HEAP_OP_INPLACE_FLAG,
            [base_1m as i64, half_str as i64, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        // SAFETY: `appended` is a live string reference on `heap`.
        unsafe { bytes(&mut ctx4m, HEAP_STRING_LEN, [appended as i64, 0, 0]) },
        (STATUS_OK, ((1 << 20) + half_len) as u64)
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn string_copy_budget_and_cancellation_release_unpublished_reservations() {
    use wings_abi::{HEAP_CONCAT_STRINGS, HEAP_STRING_BYTES, HEAP_STRING_FROM_BYTES};
    for operation in [
        HEAP_STRING_FROM_BYTES,
        HEAP_STRING_BYTES,
        HEAP_CONCAT_STRINGS,
    ] {
        let budgets: &[u64] = if operation == HEAP_STRING_FROM_BYTES {
            &[0, 1, 2, 64, 128, 256, 258, 300, 512]
        } else {
            &[0, 1, 2, 64, 128, 256]
        };
        for &steps in budgets {
            let (runtime, mut heap) = fixture(4);
            let flag = std::sync::atomic::AtomicU32::new(0);
            let mut context = context(&mut heap, &flag);
            context.slow_path = Some(resume_one_step);
            let original = raw_bytes(&mut heap, &vec![b'a'; 65536]);
            heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
                .unwrap();
            rebind_heap(&mut context, &mut heap);
            // SAFETY: `context` is freshly bound to `heap` with `original` committed.
            let (status, string) = unsafe {
                bytes(
                    &mut context,
                    HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            };
            assert_eq!(status, STATUS_OK);
            let roots = [original, string];
            let frame = ShadowFrame {
                previous: std::ptr::null(),
                slots: roots.as_ptr(),
                count: roots.len(),
            };
            context.roots = &frame;
            let source = if operation == HEAP_STRING_FROM_BYTES {
                original
            } else {
                string
            };
            let other = if operation == HEAP_CONCAT_STRINGS {
                let empty = raw_bytes(&mut heap, &[]);
                rebind_heap(&mut context, &mut heap);
                // SAFETY: `context` is freshly bound to `heap` with `frame` live.
                let (status, empty) =
                    unsafe { bytes(&mut context, HEAP_STRING_FROM_BYTES, [empty as i64, 0, 0]) };
                assert_eq!(status, STATUS_OK);
                heap.commit_typed(wings_abi::ValueType::StringRef, empty as i64)
                    .unwrap();
                empty
            } else {
                0
            };
            // Warm up one full operation so the elastic heap table and the
            // incremental root array reach their steady-state capacities, then
            // collect the warm-up output. Measured usage must stay flat.
            context.remaining_steps = 4096;
            rebind_heap(&mut context, &mut heap);
            // SAFETY: `context` is freshly bound to `heap` with `source` rooted in `frame`.
            let (warm_status, _) =
                unsafe { bytes(&mut context, operation, [source as i64, other as i64, 0]) };
            assert_eq!(warm_status, STATUS_OK);
            // SAFETY: `context.roots` points to live stack `frame`.
            unsafe { heap.collect(context.roots) }.unwrap();
            let before = runtime.used();
            context.remaining_steps = steps;
            rebind_heap(&mut context, &mut heap);
            assert_eq!(
                // SAFETY: `context` is freshly bound to `heap` with live `frame` and `flag`.
                unsafe { bytes(&mut context, operation, [source as i64, other as i64, 0]) },
                (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
            );
            assert_eq!(runtime.used(), before);
            context.remaining_steps = 4096;
            flag.store(1, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(
                // SAFETY: `context` is bound to `heap` with live `frame` and `flag`.
                unsafe { bytes(&mut context, operation, [source as i64, other as i64, 0]) },
                (wings_abi::STATUS_CANCELLED, 79)
            );
            flag.store(0, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(runtime.used(), before);
            drop(heap);
            assert_eq!(runtime.used(), Resources::default());
        }
    }
}

#[test]
fn string_copy_admission_rejects_at_each_resource_level_without_leaking() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    for level in 0..3 {
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&account, 4).unwrap();
        let original = raw_bytes(&mut heap, b"hello");
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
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
        let before = levels.map(ResourceAccount::used);
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with `original` committed.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_FROM_BYTES,
                    [original as i64, 0, 0],
                )
            },
            (STATUS_HEAP_EXHAUSTED, 79)
        );
        assert_eq!(levels.map(ResourceAccount::used), before);
        drop(guard);
        // SAFETY: `context` is bound to `heap` with `original` committed.
        let (status, _) = unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_FROM_BYTES,
                [original as i64, 0, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        drop((heap, account, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn string_equality_compares_contents_without_allocating_and_survives_every_gc_checkpoint() {
    let cases = [
        (String::new(), String::new(), true),
        ("中😀\0".into(), "中😀\0".into(), true),
        ("é".into(), "e\u{301}".into(), false),
        ("a".repeat(65536), "a".repeat(65536), true),
        ("a".repeat(255), "a".repeat(255), true),
        ("a".repeat(256), "a".repeat(256), true),
        ("a".repeat(257), "a".repeat(257), true),
        ("b".to_string() + &"a".repeat(256), "a".repeat(257), false),
        ("a".repeat(65535) + "b", "a".repeat(65536), false),
        ("a".repeat(256), "a".repeat(257), false),
    ];
    for (first, second, expected) in cases {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        let mut sources = [0; 2];
        for (index, value) in [first, second].iter().enumerate() {
            // SAFETY: `context` is bound to `heap` with null roots; `value` bytes stay live for the call.
            let (status, reference) = unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_LITERAL,
                    [value.as_ptr() as usize as i64, value.len() as i64, 0],
                )
            };
            assert_eq!(status, STATUS_OK);
            sources[index] = reference;
        }
        assert_ne!(sources[0], sources[1]);
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: sources.as_ptr(),
            count: 2,
        };
        context.roots = &frame;
        context.slow_path = Some(collect_on_resume);
        // Warm up the incremental root array so byte equality measures leaks only.
        // SAFETY: `context.roots` points to live stack `frame`.
        unsafe { heap.collect(context.roots) }.unwrap();
        let before = runtime.used();
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with both sources rooted in `frame`.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_EQUAL_STRINGS,
                    [sources[0] as i64, sources[1] as i64, 0],
                )
            },
            (STATUS_OK, u64::from(expected))
        );
        assert_eq!(runtime.used(), before);
        assert!(heap.stats().collections > 0);
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn string_equality_checks_budget_cancel_invalid_types_and_stale_roots_without_output_commit() {
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let value = "a".repeat(65536);
    // SAFETY: `context` is bound to `heap` with null roots; `value` bytes stay live for the call.
    let (status, source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [value.as_ptr() as usize as i64, value.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    // SAFETY: `context` is bound to `heap` with null roots; `value` bytes stay live for the call.
    let (status, peer) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [value.as_ptr() as usize as i64, value.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let before = runtime.used();
    // Identical handle short-circuits in 1 step after the upfront checkpoint.
    context.remaining_steps = 1;
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `source` is a live string handle.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_EQUAL_STRINGS,
                [source as i64, source as i64, 0],
            )
        },
        (STATUS_OK, 1)
    );
    for steps in [0, 1, 128, 256] {
        context.remaining_steps = steps;
        assert_eq!(
            // SAFETY: `context` is bound to `heap` and both handles are live.
            unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_EQUAL_STRINGS,
                    [source as i64, peer as i64, 0],
                )
            },
            (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
        );
        assert_eq!(runtime.used(), before);
    }
    context.remaining_steps = 4096;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with live `flag`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_EQUAL_STRINGS,
                [source as i64, source as i64, 0],
            )
        },
        (wings_abi::STATUS_CANCELLED, 79)
    );
    flag.store(0, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, wrong_type) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [0, 0, 0]) };
    assert_eq!(status, STATUS_OK);
    for operands in [
        [wrong_type as i64, source as i64, 0],
        [source as i64, wrong_type as i64, 0],
        [0, source as i64, 0],
    ] {
        assert_eq!(
            // SAFETY: `context` is bound to `heap`; mismatched or zero handles fail validation.
            unsafe { bytes(&mut context, wings_abi::HEAP_EQUAL_STRINGS, operands) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with null roots; stale handle fails validation.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_EQUAL_STRINGS,
                [source as i64, source as i64, 0],
            )
        },
        (STATUS_INVALID_ROOT, 79)
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
