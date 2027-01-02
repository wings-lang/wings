use super::*;
use wings_stdlib::Runtime;

#[test]
fn sha256_hmac_ct_eq_and_base64url_handle_preemption_cancel_and_roundtrip() {
    let records = [wings_abi::RecordSchema {
        name: "$Opt$bytes".into(),
        fields: vec![
            ("present".into(), wings_abi::ValueType::Bool),
            ("value".into(), wings_abi::ValueType::BytesRef),
        ],
    }];
    let limits = Resources {
        bytes: 16 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new_with_records(&account, 32, &records).unwrap();
    let opt_bytes = 0i64;
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    context.remaining_steps = 1_000_000;

    let one_mib = raw_bytes(&mut heap, &vec![b'a'; 1 << 20]);
    let one_mib_copy = raw_bytes(&mut heap, &vec![b'a'; 1 << 20]);
    let mut one_mib_diff_vec = vec![b'a'; 1 << 20];
    *one_mib_diff_vec.last_mut().unwrap() = b'b';
    let one_mib_diff = raw_bytes(&mut heap, &one_mib_diff_vec);
    let long_key = raw_bytes(&mut heap, &[0xaa; 131]);
    let rfc_msg = raw_bytes(
        &mut heap,
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    let raw_url_bytes = raw_bytes(&mut heap, &[0xfb, 0xff, 0xbf, 0x01]);
    let roots = [
        one_mib,
        one_mib_copy,
        one_mib_diff,
        long_key,
        rfc_msg,
        raw_url_bytes,
    ];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: roots.len(),
    };
    context.roots = &frame;
    context.slow_path = Some(collect_on_resume);

    // 1 MiB SHA-256 preempts when given small step budget (needs 4096 checkpoints).
    rebind_heap(&mut context, &mut heap);
    context.remaining_steps = 64;
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with `one_mib` rooted in `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::Sha256 as u32,
                [one_mib as i64, 0, 0],
            )
        },
        (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
    );

    // Cancellation stops SHA-256 promptly.
    context.remaining_steps = 1_000_000;
    flag.store(1, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with live `flag` and `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::Sha256 as u32,
                [one_mib as i64, 0, 0],
            )
        },
        (wings_abi::STATUS_CANCELLED, 79)
    );
    flag.store(0, std::sync::atomic::Ordering::SeqCst);

    // Full 1 MiB SHA-256 completes and matches pure-Rust digest.
    context.remaining_steps = 1_000_000;
    // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
    let (status, digest_word) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::Sha256 as u32,
            [one_mib as i64, 0, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let digest_ref = heap.heap.import_reference(digest_word).unwrap();
    assert_eq!(
        heap.heap.bytes(digest_ref).unwrap(),
        wings_stdlib::crypto::Sha256::digest(&vec![b'a'; 1 << 20])
    );

    // HMAC-SHA-256 RFC 4231 test case 6 (>64B key).
    rebind_heap(&mut context, &mut heap);
    context.remaining_steps = 1_000_000;
    // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
    let (status, mac_word) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::HmacSha256 as u32,
            [rfc_msg as i64, long_key as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let mac_ref = heap.heap.import_reference(mac_word).unwrap();
    let expected_mac = wings_stdlib::crypto::HmacSha256::mac(
        &[0xaa; 131],
        b"Test Using Larger Than Block-Size Key - Hash Key First",
    );
    assert_eq!(heap.heap.bytes(mac_ref).unwrap(), expected_mac);

    // ct_eq equal, unequal at last byte, and unequal length, plus preemption on 1 MiB.
    rebind_heap(&mut context, &mut heap);
    context.remaining_steps = 1_000_000;
    assert_eq!(
        // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::ConstantTimeEq as u32,
                [one_mib as i64, one_mib_copy as i64, 0],
            )
        },
        (STATUS_OK, 1)
    );
    assert_eq!(
        // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::ConstantTimeEq as u32,
                [one_mib as i64, one_mib_diff as i64, 0],
            )
        },
        (STATUS_OK, 0)
    );
    assert_eq!(
        // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::ConstantTimeEq as u32,
                [one_mib as i64, long_key as i64, 0],
            )
        },
        (STATUS_OK, 0)
    );
    context.remaining_steps = 32;
    assert_eq!(
        // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::ConstantTimeEq as u32,
                [one_mib as i64, one_mib_copy as i64, 0],
            )
        },
        (wings_abi::STATUS_BUDGET_EXHAUSTED, 79)
    );

    // Base64Url encode + decode roundtrip & padded rejection.
    context.remaining_steps = 1_000_000;
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
    let (status, b64u_str) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::Base64Url as u32,
            [raw_url_bytes as i64, 0, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let b64u_ref = heap.heap.import_reference(b64u_str).unwrap();
    assert_eq!(heap.heap.string_bytes(b64u_ref).unwrap(), b"-_-_AQ");

    let mut roots2 = roots.to_vec();
    roots2.push(b64u_str);
    let frame_with_b64u = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots2.as_ptr(),
        count: roots2.len(),
    };
    context.roots = &frame_with_b64u;

    let padded_lit = b"-_-_AQ==";
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `padded_lit` is a valid static byte slice and `context` is valid.
    let (status, padded_str) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STRING_LITERAL,
            [padded_lit.as_ptr() as i64, padded_lit.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let mut roots3 = roots2;
    roots3.push(padded_str);
    let frame2 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots3.as_ptr(),
        count: roots3.len(),
    };
    context.roots = &frame2;
    rebind_heap(&mut context, &mut heap);

    // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
    let (status, decoded_opt) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::FromBase64Url as u32,
            [b64u_str as i64, 0, opt_bytes],
        )
    };
    assert_eq!(status, STATUS_OK);
    let opt_ref = heap.heap.import_reference(decoded_opt).unwrap();
    assert_eq!(heap.heap.get(opt_ref, 0).unwrap(), RecordValue::Bool(true));
    let RecordValue::Ref(payload_ref) = heap.heap.get(opt_ref, 1).unwrap() else {
        panic!("expected bytes ref");
    };
    assert_eq!(
        heap.heap.bytes(payload_ref).unwrap(),
        &[0xfb, 0xff, 0xbf, 0x01]
    );

    // Padded Base64URL must return null (present=false).
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` holds valid heap and shadow-root pointers for this test.
    let (status, bad_opt) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_STDLIB_BASE + Runtime::FromBase64Url as u32,
            [padded_str as i64, 0, opt_bytes],
        )
    };
    assert_eq!(status, STATUS_OK);
    let bad_ref = heap.heap.import_reference(bad_opt).unwrap();
    assert_eq!(heap.heap.get(bad_ref, 0).unwrap(), RecordValue::Bool(false));

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn sha256_fails_gracefully_with_heap_exhausted_and_zero_leak() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 8).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    context.remaining_steps = 10_000;

    let input = raw_bytes(&mut heap, b"hello");
    let roots = [input];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: roots.len(),
    };
    context.roots = &frame;
    rebind_heap(&mut context, &mut heap);

    // Exhaust the process byte quota so allocating the 32-byte digest fails.
    let remaining = account.limit().bytes - account.used().bytes;
    let fill = account
        .reserve(Resources {
            bytes: remaining.saturating_sub(16),
            ..Resources::default()
        })
        .unwrap();
    let before = runtime.used();
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with `input` rooted in `frame`.
        unsafe {
            bytes(
                &mut context,
                wings_abi::HEAP_STDLIB_BASE + Runtime::Sha256 as u32,
                [input as i64, 0, 0],
            )
        },
        (STATUS_HEAP_EXHAUSTED, 79)
    );
    assert_eq!(runtime.used(), before);
    drop(fill);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
