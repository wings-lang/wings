use super::*;
use wings_stdlib::Runtime;

fn literal(context: &mut ScalarContext, text: &str) -> u64 {
    // SAFETY: Caller passes a valid `context` bound to a live `AotHeap`; `text` bytes stay live for the call.
    let (status, reference) = unsafe {
        bytes(
            context,
            wings_abi::HEAP_STRING_LITERAL,
            [text.as_ptr() as i64, text.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    reference
}

#[test]
fn byte_encoders_reject_expansion_and_refund_interrupted_buffers() {
    let limits = Resources {
        bytes: 16 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 8).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    context.remaining_steps = 1_000_000;
    // 3 MiB + 1 byte expands past 4 MiB under hex (2x), base64 (4/3x), and url (3x).
    let oversize_input_len = (3 << 20) + 1;
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, input) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_FILL_BYTES,
            [oversize_input_len, 255, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, shorter) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [4096, 255, 0]) };
    assert_eq!(status, STATUS_OK);
    let slots = [input, shorter];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: slots.len(),
    };
    context.roots = &frame;
    let baseline = runtime.used();
    for function in [Runtime::Hex, Runtime::Base64, Runtime::Url] {
        let operation = wings_abi::HEAP_STDLIB_BASE + function as u32;
        context.remaining_steps = 1_000_000;
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with `input` rooted in `frame`.
            unsafe { bytes(&mut context, operation, [input as i64, 0, 0]) },
            (wings_abi::STATUS_INVALID_STRING, 79)
        );
        context.remaining_steps = match function {
            Runtime::Base64 => 10,
            Runtime::Hex => 32,
            _ => 68,
        };
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with `shorter` rooted in `frame`.
            unsafe { bytes(&mut context, operation, [shorter as i64, 0, 0]) },
            (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
        );
        context.remaining_steps = 1000;
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with `input` rooted in `frame`.
            unsafe { bytes(&mut context, operation, [input as i64, 0, 0]) },
            (wings_abi::STATUS_CANCELLED, 79)
        );
        flag.store(0, std::sync::atomic::Ordering::SeqCst);
        assert!(std::ptr::eq(context.roots, &frame));
        assert_eq!(runtime.used(), baseline);
    }
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn string_methods_bound_output_and_restore_roots_on_failure() {
    let limits = Resources {
        bytes: 16 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 32).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    context.remaining_steps = 1_000_000;
    let half_plus_one = (crate::heap::MAX_BYTES / 2) + 1;
    let long_bytes = raw_bytes(&mut heap, &vec![b'a'; half_plus_one]);
    let expanding_bytes = raw_bytes(
        &mut heap,
        "İ".repeat((crate::heap::MAX_BYTES / 3) + 1).as_bytes(),
    );
    let init_roots = [long_bytes, expanding_bytes];
    let init_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: init_roots.as_ptr(),
        count: init_roots.len(),
    };
    context.roots = &init_frame;
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is bound to `heap` with `long_bytes` rooted in `init_frame`.
    let (st, long_u64) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_FROM_BYTES,
            [long_bytes as i64, 0, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    // SAFETY: `context` is bound to `heap` with `expanding_bytes` rooted in `init_frame`.
    let (st, expanding_u64) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_FROM_BYTES,
            [expanding_bytes as i64, 0, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    let split_long = literal(&mut context, &"a".repeat(2048));
    let single_u64 = literal(&mut context, "a");
    let double_u64 = literal(&mut context, "aa");
    let empty_u64 = literal(&mut context, "");
    let short_u64 = literal(&mut context, "a中a");
    let roots = [
        long_u64,
        single_u64,
        double_u64,
        empty_u64,
        expanding_u64,
        short_u64,
        split_long,
    ];
    let [long, single, double, empty, expanding, short, split_long] = roots.map(|word| word as i64);
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: roots.len(),
    };
    context.roots = &frame;
    context.slow_path = Some(collect_on_resume);
    let call = |context: &mut ScalarContext, heap: &mut AotHeap, function: Runtime, args| {
        rebind_heap(context, heap);
        // SAFETY: `context` is freshly bound to `heap` with live `frame` rooting all inputs.
        unsafe { bytes(context, wings_abi::HEAP_STDLIB_BASE + function as u32, args) }
    };
    for (function, args) in [
        (Runtime::Replace, [long, single, double]),
        (Runtime::Replace, [short, empty, empty]),
        (Runtime::Split, [short, empty, 0]),
        (Runtime::Split, [split_long, single, 0]),
        (Runtime::Lowercase, [expanding, 0, 0]),
    ] {
        context.remaining_steps = 10_000_000;
        context.slow_path = Some(resume_one_step);
        assert_eq!(
            call(&mut context, &mut heap, function, args),
            (wings_abi::STATUS_INVALID_STRING, 79)
        );
    }
    context.slow_path = Some(collect_on_resume);
    for budget in 0..32 {
        context.remaining_steps = budget;
        let (status, result) = call(&mut context, &mut heap, Runtime::Split, [short, single, 0]);
        assert!(std::ptr::eq(context.roots, &frame));
        if status == STATUS_OK {
            assert!(heap.heap.import_reference(result).is_ok());
        } else {
            assert_eq!((status, result), (wings_abi::STATUS_BUDGET_EXHAUSTED, 79));
        }
        // SAFETY: `context.roots` points to live stack `frame`.
        unsafe { heap.collect(context.roots) }.unwrap();
        assert_eq!(heap.stats().allocated, roots.len());
    }
    let baseline = runtime.used();
    for function in [
        Runtime::Contains,
        Runtime::Lowercase,
        Runtime::Split,
        Runtime::Replace,
    ] {
        let args = [long, short, empty];
        context.remaining_steps = 5;
        assert_eq!(
            call(&mut context, &mut heap, function, args),
            (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
        );
        context.remaining_steps = 1000;
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            call(&mut context, &mut heap, function, args),
            (wings_abi::STATUS_CANCELLED, 79)
        );
        flag.store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(runtime.used(), baseline);
    }
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn string_index_slice_and_trim_keep_sources_live_through_every_gc_checkpoint() {
    for text in [
        String::new(),
        "Aé中😀Z\0e\u{301}".into(),
        "a".repeat(255) + "é中😀z",
        " ".repeat(255) + "\u{3000}界 a\u{a0}",
        "a".repeat(65536),
    ] {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        // SAFETY: `context` is bound to `heap` with null roots; `text` bytes stay live for the call.
        let (status, source) = unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_LITERAL,
                [text.as_ptr() as usize as i64, text.len() as i64, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        let roots = [source];
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: roots.as_ptr(),
            count: 1,
        };
        context.roots = &frame;
        context.slow_path = Some(collect_on_resume);
        let count = text.chars().count();
        let baseline = runtime.used();
        context.remaining_steps = 4096;
        // SAFETY: `context` is bound to `heap` with `source` rooted in `frame`.
        let (status, trimmed) = unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + wings_stdlib::Runtime::Trim as u32,
                [source as i64, 0, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        let trimmed = heap.heap.import_reference(trimmed).unwrap();
        assert_eq!(
            heap.heap.string_view(trimmed).unwrap(),
            (text.trim().as_bytes(), text.trim().chars().count())
        );
        // SAFETY: `context.roots` points to live stack `frame`.
        unsafe { heap.collect(context.roots) }.unwrap();
        assert_eq!(runtime.used(), baseline);
        rebind_heap(&mut context, &mut heap);
        for index in [0, 1, 255, 256, 257, count.saturating_sub(1)] {
            let Some(expected) = text.chars().nth(index) else {
                continue;
            };
            context.remaining_steps = 4096;
            assert_eq!(
                // SAFETY: `context` is freshly bound to `heap` with `source` rooted in `frame`.
                unsafe {
                    bytes(
                        &mut context,
                        wings_abi::HEAP_STRING_AT,
                        [source as i64, index as i64, 0],
                    )
                },
                (STATUS_OK, u64::from(expected))
            );
            assert_eq!(runtime.used(), baseline);
        }
        for (start, length) in [
            (0, 0),
            (0, count),
            (count, 0),
            (count.saturating_sub(1), usize::from(count > 0)),
            (1.min(count), count.saturating_sub(2)),
            (255.min(count), 3.min(count.saturating_sub(255))),
        ] {
            context.remaining_steps = 4096;
            rebind_heap(&mut context, &mut heap);
            // SAFETY: `context` is freshly bound to `heap` with `source` rooted in `frame`.
            let (status, result) = unsafe {
                bytes(
                    &mut context,
                    wings_abi::HEAP_STRING_SLICE,
                    [source as i64, start as i64, length as i64],
                )
            };
            assert_eq!(status, STATUS_OK);
            assert_ne!(result, source);
            let reference = heap.heap.import_reference(result).unwrap();
            let expected: String = text.chars().skip(start).take(length).collect();
            assert_eq!(
                heap.heap.string_bytes(reference).unwrap(),
                expected.as_bytes()
            );
            // SAFETY: `context.roots` points to live stack `frame`.
            unsafe { heap.collect(context.roots) }.unwrap();
            assert_eq!(runtime.used(), baseline);
            assert_eq!(heap.stats().allocated, 1);
        }
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn string_index_and_slice_reject_bounds_budget_cancel_and_stale_types_without_output() {
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let text = "a".repeat(65536);
    // SAFETY: `context` is bound to `heap` with null roots; `text` bytes stay live for the call.
    let (status, source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [text.as_ptr() as usize as i64, text.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let baseline = runtime.used();
    for (operation, start, length) in [
        (wings_abi::HEAP_STRING_AT, -1, 0),
        (wings_abi::HEAP_STRING_AT, 65536, 0),
        (wings_abi::HEAP_STRING_AT, i64::MAX, 0),
        (wings_abi::HEAP_STRING_SLICE, -1, 0),
        (wings_abi::HEAP_STRING_SLICE, 0, -1),
        (wings_abi::HEAP_STRING_SLICE, 65536, 1),
        (wings_abi::HEAP_STRING_SLICE, 65537, 0),
        (wings_abi::HEAP_STRING_SLICE, i64::MAX, i64::MAX),
    ] {
        context.remaining_steps = 4096;
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with null roots; out-of-range bounds fail validation.
            unsafe { bytes(&mut context, operation, [source as i64, start, length]) },
            (wings_abi::STATUS_INVALID_STRING_INDEX, 79)
        );
        assert_eq!(runtime.used(), baseline);
    }
    let utf8_text = "é".repeat(32768);
    // SAFETY: `context` is bound to `heap` with null roots; `utf8_text` bytes stay live for the call.
    let (utf8_status, utf8_source) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [
                utf8_text.as_ptr() as usize as i64,
                utf8_text.len() as i64,
                0,
            ],
        )
    };
    assert_eq!(utf8_status, STATUS_OK);
    // Root both sources: with the small initial heap capacity, slice allocation
    // can trigger GC and would otherwise free them mid-test.
    let roots = [source, utf8_source];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: 2,
    };
    context.roots = &frame;
    // Warm up one full slice so the elastic heap table and the incremental
    // root array reach their steady-state capacities, then collect the output.
    context.remaining_steps = 4096;
    // SAFETY: `context` is bound to `heap` with both strings rooted in `frame`.
    let (warm_status, _) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_SLICE,
            [source as i64, 0, 1024],
        )
    };
    assert_eq!(warm_status, STATUS_OK);
    // SAFETY: `context.roots` points to live stack `frame`.
    unsafe { heap.collect(context.roots) }.unwrap();
    let baseline = runtime.used();
    // ASCII HEAP_STRING_AT completes in O(1) (1 step); multi-byte UTF-8 scans 256B chunks.
    context.remaining_steps = 0;
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with `source` rooted in `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_AT,
                [source as i64, 65535, 0],
            )
        },
        (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
    );
    context.remaining_steps = 1;
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with `source` rooted in `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STRING_AT,
                [source as i64, 65535, 0],
            )
        },
        (STATUS_OK, u64::from(b'a'))
    );
    for (target, operation, start, length, budgets) in [
        (
            utf8_source,
            wings_abi::HEAP_STDLIB_BASE + wings_stdlib::Runtime::Trim as u32,
            0,
            0,
            &[0, 1, 128, 256, 300][..],
        ),
        (
            utf8_source,
            wings_abi::HEAP_STRING_AT,
            32767,
            0,
            &[0, 1, 128, 255][..],
        ),
        (
            source,
            wings_abi::HEAP_STRING_SLICE,
            0,
            65536,
            &[0, 1, 256][..],
        ),
        (
            utf8_source,
            wings_abi::HEAP_STRING_SLICE,
            0,
            32768,
            &[0, 1, 256, 300][..],
        ),
    ] {
        for steps in budgets {
            context.remaining_steps = *steps;
            assert_eq!(
                // SAFETY: `context` is bound to `heap` with `target` rooted in `frame`.
                unsafe { bytes(&mut context, operation, [target as i64, start, length]) },
                (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
            );
            assert_eq!(runtime.used(), baseline);
        }
        context.remaining_steps = 4096;
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with live `flag` and `frame`.
            unsafe { bytes(&mut context, operation, [target as i64, start, length]) },
            (wings_abi::STATUS_CANCELLED, 79)
        );
        flag.store(0, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(runtime.used(), baseline);
    }
    // SAFETY: `context` is bound to `heap` with live `frame`.
    let (status, wrong_type) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [0, 0, 0]) };
    assert_eq!(status, STATUS_OK);
    for operation in [wings_abi::HEAP_STRING_AT, wings_abi::HEAP_STRING_SLICE] {
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with live `frame`; wrong tag fails validation.
            unsafe { bytes(&mut context, operation, [wrong_type as i64, 0, 0]) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    context.roots = std::ptr::null();
    rebind_heap(&mut context, &mut heap);
    for operation in [wings_abi::HEAP_STRING_AT, wings_abi::HEAP_STRING_SLICE] {
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with null roots; stale handle fails validation.
            unsafe { bytes(&mut context, operation, [source as i64, 0, 0]) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn join_uppercase_try_to_str_and_index_of_enforce_bounds_budget_and_cancel() {
    let records = [
        wings_abi::RecordSchema {
            name: "$Opt$int".into(),
            fields: vec![
                ("present".into(), wings_abi::ValueType::Bool),
                ("value".into(), wings_abi::ValueType::Int),
            ],
        },
        wings_abi::RecordSchema {
            name: "$Opt$str".into(),
            fields: vec![
                ("present".into(), wings_abi::ValueType::Bool),
                ("value".into(), wings_abi::ValueType::StringRef),
            ],
        },
    ];
    let limits = Resources {
        bytes: 16 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new_with_records(&account, 32, &records).unwrap();
    let opt_int = 0i64;
    let opt_str = 1i64;
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    context.remaining_steps = 1_000_000;

    let expanding_upper_bytes = raw_bytes(
        &mut heap,
        "ΐ".repeat((crate::heap::MAX_BYTES / 6) + 1).as_bytes(),
    );
    let half_bytes = raw_bytes(&mut heap, &vec![b'a'; crate::heap::MAX_BYTES / 2]);
    let init_roots = [expanding_upper_bytes, half_bytes];
    let init_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: init_roots.as_ptr(),
        count: init_roots.len(),
    };
    context.roots = &init_frame;
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is bound to `heap` with `expanding_upper_bytes` rooted in `init_frame`.
    let (st, expanding_upper) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_FROM_BYTES,
            [expanding_upper_bytes as i64, 0, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    // SAFETY: `context` is bound to `heap` with `half_bytes` rooted in `init_frame`.
    let (st, half) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_FROM_BYTES,
            [half_bytes as i64, 0, 0],
        )
    };
    assert_eq!(st, STATUS_OK);
    let sample_str = literal(&mut context, "甲a");
    let needle_a = literal(&mut context, "a");
    let empty_str = literal(&mut context, "");
    let one_byte = literal(&mut context, ",");
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, valid_utf8) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_FILL_BYTES,
            [1024, b'x' as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, invalid_utf8) =
        unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [16, 0xff, 0]) };
    assert_eq!(status, STATUS_OK);

    let empty_layout = heap.heap.layout_for_index(0);
    let cons_layout = heap.heap.layout_for_index(2);
    let half_ref = heap.heap.import_reference(half).unwrap();
    let nil = heap
        .heap
        .allocate(empty_layout, &[RecordValue::Unit])
        .unwrap();
    let one_node = heap
        .heap
        .allocate(
            cons_layout,
            &[RecordValue::Ref(half_ref), RecordValue::Ref(nil)],
        )
        .unwrap();
    let two_nodes = heap
        .heap
        .allocate(
            cons_layout,
            &[RecordValue::Ref(half_ref), RecordValue::Ref(one_node)],
        )
        .unwrap();

    let roots = [
        expanding_upper,
        sample_str,
        needle_a,
        half,
        empty_str,
        one_byte,
        valid_utf8,
        invalid_utf8,
        two_nodes.encoded(),
    ];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: roots.len(),
    };
    context.roots = &frame;

    // [str].join: exact 4 MiB succeeds; 4 MiB + 1 byte fails with STATUS_INVALID_STRING.
    context.remaining_steps = 1_000_000;
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with all inputs rooted in `frame`.
    let (status, joined_exact) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::Join as u32,
            [two_nodes.encoded() as i64, empty_str as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let joined_ref = heap.heap.import_reference(joined_exact).unwrap();
    assert_eq!(
        heap.heap.string_bytes(joined_ref).unwrap().len(),
        crate::heap::MAX_BYTES
    );

    context.remaining_steps = 1_000_000;
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with all inputs rooted in `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::Join as u32,
                [two_nodes.encoded() as i64, one_byte as i64, 0],
            )
        },
        (wings_abi::STATUS_INVALID_STRING, 79)
    );

    // Uppercase expansion over 4 MiB fails with STATUS_INVALID_STRING.
    context.remaining_steps = 1_000_000;
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with `expanding_upper` rooted in `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::Uppercase as u32,
                [expanding_upper as i64, 0, 0],
            )
        },
        (wings_abi::STATUS_INVALID_STRING, 79)
    );

    // str.index_of returns scalar index 1 for "甲a".index_of("a").
    context.remaining_steps = 1000;
    // SAFETY: `context` is bound to `heap` with `sample_str` and `needle_a` rooted in `frame`.
    let (status, found) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::IndexOf as u32,
            [sample_str as i64, needle_a as i64, opt_int],
        )
    };
    assert_eq!(status, STATUS_OK);
    let found_ref = heap.heap.import_reference(found).unwrap();
    assert_eq!(
        heap.heap.get(found_ref, 0).unwrap(),
        RecordValue::Bool(true)
    );
    assert_eq!(heap.heap.get(found_ref, 1).unwrap(), RecordValue::Int(1));

    // bytes.try_to_str returns null (present=false) on invalid UTF-8.
    context.remaining_steps = 1000;
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with `invalid_utf8` rooted in `frame`.
    let (status, decoded_bad) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::BytesTryToStr as u32,
            [invalid_utf8 as i64, 0, opt_str],
        )
    };
    assert_eq!(status, STATUS_OK);
    let bad_ref = heap.heap.import_reference(decoded_bad).unwrap();
    assert_eq!(heap.heap.get(bad_ref, 0).unwrap(), RecordValue::Bool(false));

    // SAFETY: `context.roots` points to live stack `frame`.
    unsafe { heap.collect(context.roots) }.unwrap();
    let baseline = runtime.used();

    // Budget exhaustion and cancellation on bytes.try_to_str must NOT turn into null.
    context.remaining_steps = 1;
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with `valid_utf8` rooted in `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::BytesTryToStr as u32,
                [valid_utf8 as i64, 0, opt_str],
            )
        },
        (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
    );
    context.remaining_steps = 1000;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with live `flag` and `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::BytesTryToStr as u32,
                [valid_utf8 as i64, 0, opt_str],
            )
        },
        (wings_abi::STATUS_CANCELLED, 79)
    );
    flag.store(0, std::sync::atomic::Ordering::SeqCst);

    // SAFETY: `context.roots` points to live stack `frame`.
    unsafe { heap.collect(context.roots) }.unwrap();
    assert_eq!(runtime.used(), baseline);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
