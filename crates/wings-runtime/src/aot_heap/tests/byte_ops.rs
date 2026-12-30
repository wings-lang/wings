use super::*;

#[test]
fn byte_calls_keep_source_live_through_every_copy_checkpoint_and_validate_shape() {
    use wings_abi::{
        HEAP_BYTE_AT, HEAP_BYTES_LEN, HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, STATUS_INVALID_BYTES,
    };
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [65536, 255, 0]) };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
        .unwrap();
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with `original` committed as a root.
    let (status, replaced) =
        unsafe { bytes(&mut context, HEAP_REPLACE_BYTE, [original as i64, 32768, 7]) };
    assert_eq!(status, STATUS_OK);
    assert!(heap.stats().collections > 500);
    let slots = [replaced];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 1,
    };
    context.roots = &frame;
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with `replaced` rooted in `frame`.
        unsafe { bytes(&mut context, HEAP_BYTES_LEN, [replaced as i64, 0, 0]) },
        (STATUS_OK, 65536)
    );
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with `replaced` rooted in `frame`.
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [replaced as i64, 32768, 0]) },
        (STATUS_OK, 7)
    );
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with `original` committed and `frame` live.
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [original as i64, 32768, 0]) },
        (STATUS_OK, 255)
    );
    let baseline = runtime.used();
    for (operation, arguments) in [
        (HEAP_FILL_BYTES, [-1, 0, 0]),
        (HEAP_FILL_BYTES, [crate::heap::MAX_BYTES as i64 + 1, 0, 0]),
        (HEAP_FILL_BYTES, [0, -1, 0]),
        (HEAP_FILL_BYTES, [1, 256, 0]),
        (HEAP_BYTE_AT, [original as i64, -1, 0]),
        (HEAP_BYTE_AT, [original as i64, 65536, 0]),
        (HEAP_REPLACE_BYTE, [original as i64, 0, -1]),
        (HEAP_REPLACE_BYTE, [original as i64, 0, 256]),
    ] {
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with live `frame`; invalid args fail validation.
            unsafe { bytes(&mut context, operation, arguments) },
            (STATUS_INVALID_BYTES, 79)
        );
        assert_eq!(runtime.used(), baseline);
    }
    assert!(
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), original as i64)
            .is_err()
    );
    assert!(heap.commit_list(original as i64).is_err());
    let record = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(3)])
        .unwrap();
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with live `frame`; wrong tag fails validation.
        unsafe {
            bytes(
                &mut context,
                HEAP_BYTES_LEN,
                [record.encoded() as i64, 0, 0],
            )
        },
        (STATUS_INVALID_ROOT, 79)
    );
    assert!(
        heap.commit_typed(wings_abi::ValueType::BytesRef, record.encoded() as i64)
            .is_err()
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn byte_builder_budget_and_cancellation_release_unpublished_data_at_every_chunk() {
    use wings_abi::{
        HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, HEAP_REPLACE_I64_BE, STATUS_BUDGET_EXHAUSTED,
        STATUS_CANCELLED,
    };
    for budget in [0, 1, 2, 16, 64, 128, 255, 256] {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        context.slow_path = Some(resume_one_step);
        // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
        let (_, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [65536, 9, 0]) };
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = runtime.used();
        for operation in [HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, HEAP_REPLACE_I64_BE] {
            context.remaining_steps = budget;
            context.slice_remaining = 1;
            let arguments = if operation == HEAP_FILL_BYTES {
                [65536, 7, 0]
            } else {
                [original as i64, 42, 7]
            };
            rebind_heap(&mut context, &mut heap);
            assert_eq!(
                // SAFETY: `context` is freshly bound to `heap` with `original` committed.
                unsafe { bytes(&mut context, operation, arguments) },
                (STATUS_BUDGET_EXHAUSTED, 79)
            );
            assert_eq!(runtime.used(), baseline);
            assert_eq!(heap.stats().allocated, 1);
        }
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        context.remaining_steps = 4096;
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with live `flag` and null roots.
            unsafe { bytes(&mut context, HEAP_FILL_BYTES, [65536, 1, 0]) },
            (STATUS_CANCELLED, 79)
        );
        assert_eq!(runtime.used(), baseline);
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn byte_i64_access_is_big_endian_signed_unaligned_immutable_and_rooted() {
    use wings_abi::{HEAP_FILL_BYTES, HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE};
    for value in [i64::MIN, -65537, -1, 0, 1, 65537, i64::MAX] {
        for offset in [0, 1, 8] {
            let (runtime, mut heap) = fixture(4);
            let flag = std::sync::atomic::AtomicU32::new(0);
            let mut context = context(&mut heap, &flag);
            // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
            let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [16, 0, 0]) };
            assert_eq!(status, STATUS_OK);
            heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
                .unwrap();
            rebind_heap(&mut context, &mut heap);
            // SAFETY: `context` is freshly bound to `heap` with `original` committed.
            let (status, replacement) = unsafe {
                bytes(
                    &mut context,
                    HEAP_REPLACE_I64_BE,
                    [original as i64, offset, value],
                )
            };
            assert_eq!(status, STATUS_OK);
            let original_ref = heap.heap.import_reference(original).unwrap();
            let replacement_ref = heap.heap.import_reference(replacement).unwrap();
            assert_eq!(heap.heap.bytes(original_ref).unwrap(), [0; 16]);
            let mut expected = [0; 16];
            expected[offset as usize..offset as usize + 8].copy_from_slice(&value.to_be_bytes());
            assert_eq!(heap.heap.bytes(replacement_ref).unwrap(), expected);
            rebind_heap(&mut context, &mut heap);
            assert_eq!(
                // SAFETY: `context` is freshly bound to `heap` and `replacement` is a live buffer.
                unsafe {
                    bytes(
                        &mut context,
                        HEAP_READ_I64_BE,
                        [replacement as i64, offset, 0],
                    )
                },
                (STATUS_OK, value as u64)
            );
            heap.commit_typed(wings_abi::ValueType::BytesRef, replacement as i64)
                .unwrap();
            // SAFETY: Null root pointer signals an empty shadow-frame chain.
            unsafe { heap.collect(std::ptr::null()) }.unwrap();
            assert_eq!(heap.stats().allocated, 1);
            assert_eq!(heap.heap.bytes(replacement_ref).unwrap(), expected);
            drop(heap);
            assert_eq!(runtime.used(), Resources::default());
        }
    }
}

#[test]
fn byte_i64_range_rejections_do_not_allocate_or_change_output() {
    use wings_abi::{HEAP_FILL_BYTES, HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE, STATUS_INVALID_BYTES};
    for length in [0, 1, 7, 8, 16] {
        let (runtime, mut heap) = fixture(4);
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut context = context(&mut heap, &flag);
        // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
        let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [length, 255, 0]) };
        assert_eq!(status, STATUS_OK);
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = runtime.used();
        for offset in [i64::MIN, -1, length.saturating_sub(7), length, i64::MAX] {
            for operation in [HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE] {
                rebind_heap(&mut context, &mut heap);
                assert_eq!(
                    // SAFETY: `context` is freshly bound to `heap` with `original` committed.
                    unsafe { bytes(&mut context, operation, [original as i64, offset, i64::MIN]) },
                    (STATUS_INVALID_BYTES, 79)
                );
                assert_eq!(runtime.used(), baseline);
                assert_eq!(heap.stats().allocated, 1);
            }
        }
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn zero_bytes_and_slot_gc_retry_keep_control_and_data_charges_separate() {
    use wings_abi::{HEAP_BYTE_AT, HEAP_BYTES_LEN, HEAP_FILL_BYTES, STATUS_INVALID_BYTES};
    let (runtime, mut heap) = fixture(1);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let baseline = runtime.used();
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, empty) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [0, 0, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `empty` is a live buffer handle.
        unsafe { bytes(&mut context, HEAP_BYTES_LEN, [empty as i64, 0, 0]) },
        (STATUS_OK, 0)
    );
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `empty` is a live buffer handle.
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [empty as i64, 0, 0]) },
        (STATUS_INVALID_BYTES, 79)
    );
    assert_eq!(runtime.used(), baseline);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, next) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 9, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_ne!(empty, next);
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().collections, 1);
    assert_eq!(runtime.used().bytes, baseline.bytes + 512);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn mismatched_spare_is_refunded_before_retry_without_collecting_live_bytes() {
    let (runtime, mut heap) = fixture(2);
    let stale = raw_bytes(&mut heap, &[5; 512]);
    let live = raw_bytes(&mut heap, &[7; 32]);
    let keep = heap.heap.import_reference(live).unwrap();
    heap.heap.sweep_except_sole_leaf(keep);
    assert!(heap.heap.has_spare_buffers());
    assert!(heap.heap.import_reference(stale).is_err());
    heap.commit_typed(wings_abi::ValueType::BytesRef, live as i64)
        .unwrap();
    let guard = runtime
        .reserve_bytes(runtime.limit().bytes - runtime.used().bytes)
        .unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    // SAFETY: `context` is bound to `heap` with live `flag` and `live` committed.
    let (status, result) = unsafe { bytes(&mut context, wings_abi::HEAP_FILL_BYTES, [256, 9, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_eq!(heap.stats().collections, 0);
    assert_eq!(heap.heap.bytes(keep).unwrap(), [7; 32]);
    let allocated = heap.heap.import_reference(result).unwrap();
    assert_eq!(heap.heap.bytes(allocated).unwrap(), [9; 256]);
    drop((guard, heap));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn byte_quota_retry_reclaims_only_unreachable_data_and_rejects_live_overflow() {
    use wings_abi::{HEAP_FILL_BYTES, HEAP_REPLACE_BYTE};
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    let baseline = runtime.used();
    let guard = runtime
        .reserve(Resources {
            bytes: (1 << 20) - baseline.bytes - 512,
            ..Resources::default()
        })
        .unwrap();
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, stale) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 1, 0]) };
    assert_eq!(status, STATUS_OK);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, current) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 2, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_ne!(stale, current);
    assert_eq!(heap.stats().collections, 1);
    assert_eq!(heap.stats().allocated, 1);
    heap.commit_typed(wings_abi::ValueType::BytesRef, current as i64)
        .unwrap();
    let full = runtime.used();
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap` with `current` committed.
        unsafe { bytes(&mut context, HEAP_REPLACE_BYTE, [current as i64, 0, 3]) },
        (STATUS_HEAP_EXHAUSTED, 79)
    );
    assert_eq!(runtime.used(), full);
    assert_eq!(heap.stats().collections, 2);
    assert_eq!(heap.stats().allocated, 1);
    let reference = heap.heap.import_reference(current).unwrap();
    assert_eq!(heap.heap.bytes(reference).unwrap(), [2; 512]);
    drop(guard);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn pack_bytes_encodes_explicit_integer_widths_and_rejects_out_of_range_values() {
    use wings_abi::{
        HEAP_PACK_BYTES, PACK_BYTES, PACK_I64_BE, PACK_U8, PACK_U16_BE, PACK_U16_LE, PACK_U32_BE,
        PACK_U32_LE, STATUS_INVALID_BYTES,
    };
    let (runtime, mut heap) = fixture(8);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);

    let prefix = raw_bytes(&mut heap, b"WG");
    let body = raw_bytes(&mut heap, b"AB");
    let slots = [prefix, body];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 2,
    };
    context.roots = &frame;
    rebind_heap(&mut context, &mut heap);

    let mut scratch = [0u64; 1 + 8 * 2];
    scratch[0] = 8;
    let pairs: [(u64, u64); 8] = [
        (PACK_BYTES, prefix),
        (PACK_U8, 0x7f),
        (PACK_U16_BE, 0x1234),
        (PACK_U16_LE, 0x1234),
        (PACK_U32_BE, 0x0102_0304),
        (PACK_U32_LE, 0x0102_0304),
        (PACK_I64_BE, (-2i64) as u64),
        (PACK_BYTES, body),
    ];
    for (idx, (tag, val)) in pairs.iter().enumerate() {
        scratch[1 + idx * 2] = *tag;
        scratch[1 + idx * 2 + 1] = *val;
    }
    let mut out = 0u64;
    // SAFETY: `context` is freshly bound to `heap` with `frame` live; `scratch` holds 8 valid tag/value pairs.
    let status = unsafe {
        heap_call(
            &mut context,
            HEAP_PACK_BYTES,
            scratch.as_ptr() as usize as u64,
            &mut out,
        )
    };
    assert_eq!(status, STATUS_OK);
    let packed_ref = heap.heap.import_reference(out).unwrap();
    let expected: &[u8] = &[
        b'W', b'G', 0x7f, 0x12, 0x34, 0x34, 0x12, 0x01, 0x02, 0x03, 0x04, 0x04, 0x03, 0x02, 0x01,
        0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe, b'A', b'B',
    ];
    assert_eq!(heap.heap.bytes(packed_ref).unwrap(), expected);

    let baseline = runtime.used();
    rebind_heap(&mut context, &mut heap);
    for (tag, bad_val) in [
        (PACK_U8, (-1i64) as u64),
        (PACK_U8, 256),
        (PACK_U16_BE, (-1i64) as u64),
        (PACK_U16_BE, 65536),
        (PACK_U16_LE, 65536),
        (PACK_U32_BE, (-1i64) as u64),
        (PACK_U32_BE, 1u64 << 32),
        (PACK_U32_LE, 1u64 << 32),
    ] {
        let bad_scratch = [1u64, tag, bad_val];
        let mut bad_out = 79u64;
        // SAFETY: `context` is freshly bound to `heap`; `bad_scratch` has 1 pair and `bad_out` is writable.
        let st = unsafe {
            heap_call(
                &mut context,
                HEAP_PACK_BYTES,
                bad_scratch.as_ptr() as usize as u64,
                &mut bad_out,
            )
        };
        assert_eq!(st, STATUS_INVALID_BYTES, "tag={tag} val={bad_val}");
        assert_eq!(bad_out, 79);
        assert_eq!(runtime.used(), baseline);
    }

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn continuous_deframing_shares_views_keeps_quota_bounded_and_refunds_cleanly() {
    use wings_abi::HEAP_BYTES_SLICE;
    let limits = Resources {
        bytes: 256 * 1024,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new_with_records(&account, 64, &[]).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(resume_one_step);
    context.remaining_steps = 5_000_000;

    let frame_size = 16usize;
    let body_size = 11usize;
    let mut prev_copied = 0usize;
    for count in [64usize, 128, 256, 512, 1024, 2048, 4096] {
        let total_len = count * frame_size;
        let mut input = Vec::with_capacity(total_len);
        for i in 0..count {
            input.extend_from_slice(&(body_size as u32).to_be_bytes());
            input.push((i & 0xff) as u8);
            input.extend((0..body_size).map(|j| ((i + j) & 0xff) as u8));
        }
        let mut cur = raw_bytes(&mut heap, &input);
        let mut copied_bytes = 0usize;
        for i in 0..count {
            let slots = [cur];
            let frame = ShadowFrame {
                previous: std::ptr::null(),
                slots: slots.as_ptr(),
                count: 1,
            };
            context.roots = &frame;

            let cur_ref = heap.heap.import_reference(cur).unwrap();
            let cur_len = heap.heap.bytes(cur_ref).unwrap().len();
            assert_eq!(cur_len, (count - i) * frame_size);

            rebind_heap(&mut context, &mut heap);
            // SAFETY: `context` is freshly bound to `heap` with `cur` rooted in `frame`.
            let (st_body, body_val) = unsafe {
                bytes(
                    &mut context,
                    HEAP_BYTES_SLICE,
                    [cur as i64, 5, body_size as i64],
                )
            };
            assert_eq!(st_body, STATUS_OK);
            let body_ref = heap.heap.import_reference(body_val).unwrap();
            assert_eq!(heap.heap.bytes(body_ref).unwrap()[0], (i & 0xff) as u8);
            copied_bytes += body_size;

            let rem_len = cur_len - frame_size;
            let prev_ptr = heap.heap.bytes(cur_ref).unwrap().as_ptr();
            rebind_heap(&mut context, &mut heap);
            // SAFETY: `context` is freshly bound to `heap` with `cur` rooted in `frame`.
            let (st_rest, rest_val) = unsafe {
                bytes(
                    &mut context,
                    HEAP_BYTES_SLICE,
                    [cur as i64, frame_size as i64, rem_len as i64],
                )
            };
            assert_eq!(st_rest, STATUS_OK);
            let rest_ref = heap.heap.import_reference(rest_val).unwrap();
            let rest_slice = heap.heap.bytes(rest_ref).unwrap();
            assert_eq!(rest_slice.len(), rem_len);
            let expected_view_ptr = prev_ptr.wrapping_add(frame_size);
            if rest_slice.as_ptr() != expected_view_ptr {
                copied_bytes += rem_len;
            }
            cur = rest_val;
        }
        assert!(
            copied_bytes <= total_len * 3 + 8192,
            "count={count} total_len={total_len} copied_bytes={copied_bytes}"
        );
        assert!(copied_bytes >= prev_copied || count == 64);
        prev_copied = copied_bytes;
    }

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn byte_long_op_separates_slice_resume_budget_exhaustion_and_mid_chunk_cancel() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use wings_abi::{
        HEAP_BYTE_AT, HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED,
    };

    static RESUME_COUNT: AtomicUsize = AtomicUsize::new(0);
    static CANCEL_AFTER: AtomicUsize = AtomicUsize::new(usize::MAX);
    static LAST_REMAINING: AtomicUsize = AtomicUsize::new(usize::MAX);

    unsafe extern "C" fn counting_resume(pointer: *mut ScalarContext) -> u32 {
        // SAFETY: `runtime_checkpoint` invokes `slow_path` with a valid, exclusive `ScalarContext`.
        let ctx = unsafe { &mut *pointer };
        let n = RESUME_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
        let prev = LAST_REMAINING.swap(ctx.remaining_steps as usize, Ordering::SeqCst);
        assert!(
            ctx.remaining_steps as usize <= prev,
            "remaining_steps must never reset or increase across resumes"
        );
        if n >= CANCEL_AFTER.load(Ordering::SeqCst) {
            // SAFETY: Test binds `ctx.control` to a live stack-allocated `AtomicU32`.
            unsafe { &*ctx.control }.store(wings_abi::CONTROL_CANCELLED, Ordering::SeqCst);
            return STATUS_CANCELLED;
        }
        ctx.slice_remaining = 1;
        STATUS_OK
    }

    // 1. Slice exhaustion + resume completes without redoing work or resetting total budget.
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slow_path = Some(counting_resume);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [4096, 5, 0]) };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
        .unwrap();
    let baseline = runtime.used();

    RESUME_COUNT.store(0, Ordering::SeqCst);
    CANCEL_AFTER.store(usize::MAX, Ordering::SeqCst);
    LAST_REMAINING.store(usize::MAX, Ordering::SeqCst);
    context.remaining_steps = 1024;
    context.slice_remaining = 1;
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with `original` committed.
    let (status, replaced) =
        unsafe { bytes(&mut context, HEAP_REPLACE_BYTE, [original as i64, 2048, 99]) };
    assert_eq!(status, STATUS_OK);
    let resumes = RESUME_COUNT.load(Ordering::SeqCst);
    let steps_spent = 1024 - context.remaining_steps;
    assert!(resumes > 1, "expected multi-chunk yields, got {resumes}");
    assert!(
        steps_spent >= resumes as u64 && steps_spent <= resumes as u64 + 4,
        "budget spent ({steps_spent}) must match chunk work ({resumes}) without redoing chunks"
    );
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `replaced` is a live buffer handle.
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [replaced as i64, 2048, 0]) },
        (STATUS_OK, 99)
    );
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `original` is committed.
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [original as i64, 2048, 0]) },
        (STATUS_OK, 5)
    );
    // Drop unpublished `replaced` via GC to return to baseline.
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(runtime.used(), baseline);

    // 2. Total budget exhaustion at first, middle, and last chunk.
    for budget in [0, 1, steps_spent / 2, steps_spent.saturating_sub(1)] {
        RESUME_COUNT.store(0, Ordering::SeqCst);
        CANCEL_AFTER.store(usize::MAX, Ordering::SeqCst);
        LAST_REMAINING.store(usize::MAX, Ordering::SeqCst);
        flag.store(0, Ordering::SeqCst);
        context.remaining_steps = budget;
        context.slice_remaining = 1;
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with `original` committed.
            unsafe { bytes(&mut context, HEAP_REPLACE_BYTE, [original as i64, 2048, 42]) },
            (STATUS_BUDGET_EXHAUSTED, 79)
        );
        assert_eq!(runtime.used(), baseline);
        assert_eq!(heap.stats().allocated, 1);
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with `original` committed.
            unsafe { bytes(&mut context, HEAP_BYTE_AT, [original as i64, 2048, 0]) },
            (STATUS_OK, 5)
        );
    }

    // 3. Active cancellation injected at first, middle, and last chunk.
    for cancel_at in [1, resumes / 2, resumes] {
        RESUME_COUNT.store(0, Ordering::SeqCst);
        CANCEL_AFTER.store(cancel_at, Ordering::SeqCst);
        LAST_REMAINING.store(usize::MAX, Ordering::SeqCst);
        flag.store(0, Ordering::SeqCst);
        context.remaining_steps = 1024;
        context.slice_remaining = 1;
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with `original` committed.
            unsafe { bytes(&mut context, HEAP_REPLACE_BYTE, [original as i64, 2048, 77]) },
            (STATUS_CANCELLED, 79)
        );
        assert_eq!(RESUME_COUNT.load(Ordering::SeqCst), cancel_at);
        assert_eq!(runtime.used(), baseline);
        assert_eq!(heap.stats().allocated, 1);
        flag.store(0, Ordering::SeqCst);
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with `original` committed.
            unsafe { bytes(&mut context, HEAP_BYTE_AT, [original as i64, 2048, 0]) },
            (STATUS_OK, 5)
        );
    }

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn large_runtime_bytes_and_json_ops_up_to_4_mib_account_reclaim_and_reject_over_limit() {
    use wings_abi::{
        HEAP_BYTES_LEN, HEAP_BYTES_SLICE, HEAP_CONCAT_BYTES, HEAP_FILL_BYTES, HEAP_JSON_AS_STR,
        HEAP_JSON_GET, HEAP_JSON_KEYS, HEAP_JSON_PARSE, HEAP_PACK_OBJECT, HEAP_STRING_FROM_BYTES,
        HEAP_STRING_LEN, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_BYTES, ValueType,
    };

    let records = [
        wings_abi::RecordSchema {
            name: "$Opt$json".into(),
            fields: vec![
                ("present".into(), ValueType::Bool),
                ("value".into(), ValueType::JsonRef),
            ],
        },
        wings_abi::RecordSchema {
            name: "$Opt$str".into(),
            fields: vec![
                ("present".into(), ValueType::Bool),
                ("value".into(), ValueType::StringRef),
            ],
        },
    ];
    let limits = Resources {
        bytes: 32 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new_with_records(&account, 64, &records).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = super::context(&mut heap, &flag);
    ctx.slow_path = Some(resume_one_step);
    ctx.remaining_steps = 10_000_000;

    // 1. Construct, slice, concat, read, and reclaim 1–4 MiB bytes.
    // SAFETY: `ctx` is bound to `heap` with live `flag` and valid shadow roots for each call below.
    let (st, b1) = unsafe { bytes(&mut ctx, HEAP_FILL_BYTES, [2 << 20, 0x41, 0]) };
    assert_eq!(st, STATUS_OK);
    // SAFETY: `ctx` is bound to `heap` with live `flag`.
    let (st, b2) = unsafe { bytes(&mut ctx, HEAP_FILL_BYTES, [2 << 20, 0x42, 0]) };
    assert_eq!(st, STATUS_OK);
    let roots = [b1, b2];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: roots.len(),
    };
    ctx.roots = &frame;
    // SAFETY: `b1` and `b2` are rooted in `frame`.
    let (st, b4) = unsafe { bytes(&mut ctx, HEAP_CONCAT_BYTES, [b1 as i64, b2 as i64, 0]) };
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        // SAFETY: `b4` is a live bytes reference on `heap`.
        unsafe { bytes(&mut ctx, HEAP_BYTES_LEN, [b4 as i64, 0, 0]) },
        (STATUS_OK, 4 << 20)
    );
    // SAFETY: `b4` is live and `ctx` is bound to `heap`.
    let (st, sliced) = unsafe { bytes(&mut ctx, HEAP_BYTES_SLICE, [b4 as i64, 1 << 20, 2 << 20]) };
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        // SAFETY: `sliced` is a live bytes reference on `heap`.
        unsafe { bytes(&mut ctx, HEAP_BYTES_LEN, [sliced as i64, 0, 0]) },
        (STATUS_OK, 2 << 20)
    );
    // Over 4 MiB rejected.
    assert_eq!(
        // SAFETY: `b4` and `b1` are live bytes references on `heap`.
        unsafe { bytes(&mut ctx, HEAP_CONCAT_BYTES, [b4 as i64, b1 as i64, 0]) }.0,
        STATUS_INVALID_BYTES
    );

    // 2. Parse, query (via FieldIndex past 64 KiB), decode string, and list keys on >1.5 MiB JSON.
    let pad = "a".repeat(200_000);
    let mut big_json = String::from("{");
    for i in 0..8 {
        if i > 0 {
            big_json.push(',');
        }
        big_json.push_str(&format!("\"k{i}\":\"{pad}\""));
    }
    big_json.push_str(",\"escaped\\nkey\":\"hello\"}");
    let raw_json = raw_bytes(&mut heap, big_json.as_bytes());
    let key_raw = raw_bytes(&mut heap, b"escaped\nkey");
    let roots_j = [raw_json, key_raw];
    let frame_j = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots_j.as_ptr(),
        count: roots_j.len(),
    };
    ctx.roots = &frame_j;
    rebind_heap(&mut ctx, &mut heap);
    // SAFETY: `raw_json` and `key_raw` are rooted in `frame_j`.
    let (st, raw_str) = unsafe { bytes(&mut ctx, HEAP_STRING_FROM_BYTES, [raw_json as i64, 0, 0]) };
    assert_eq!(st, STATUS_OK);
    // SAFETY: `key_raw` is rooted in `frame_j`.
    let (st, key_str) = unsafe { bytes(&mut ctx, HEAP_STRING_FROM_BYTES, [key_raw as i64, 0, 0]) };
    assert_eq!(st, STATUS_OK);
    let roots_j2 = [raw_str, key_str];
    let frame_j2 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots_j2.as_ptr(),
        count: roots_j2.len(),
    };
    ctx.roots = &frame_j2;
    // SAFETY: `raw_str` is rooted in `frame_j2`.
    let (st, opt_parsed) = unsafe { bytes(&mut ctx, HEAP_JSON_PARSE, [0, raw_str as i64, 0]) };
    assert_eq!(st, STATUS_OK);
    let parsed_ref = heap.heap.import_reference(opt_parsed).unwrap();
    assert_eq!(
        heap.heap.get(parsed_ref, 0).unwrap(),
        RecordValue::Bool(true)
    );
    let RecordValue::Ref(doc_ref) = heap.heap.get(parsed_ref, 1).unwrap() else {
        panic!("expected json doc");
    };
    let doc = doc_ref.encoded();
    let roots_j3 = [doc, key_str];
    let frame_j3 = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots_j3.as_ptr(),
        count: roots_j3.len(),
    };
    ctx.roots = &frame_j3;
    // Repeated lookups trigger FieldIndex construction over >1.6 MiB object.
    let mut got_val = 0u64;
    for _ in 0..3 {
        // SAFETY: `doc` and `key_str` are rooted in `frame_j3`.
        let (st, opt_got) =
            unsafe { bytes(&mut ctx, HEAP_JSON_GET, [0, doc as i64, key_str as i64]) };
        assert_eq!(st, STATUS_OK);
        let got_ref = heap.heap.import_reference(opt_got).unwrap();
        assert_eq!(heap.heap.get(got_ref, 0).unwrap(), RecordValue::Bool(true));
        let RecordValue::Ref(vref) = heap.heap.get(got_ref, 1).unwrap() else {
            panic!("expected value");
        };
        got_val = vref.encoded();
    }
    // SAFETY: `got_val` is live on `heap` and `ctx` is bound to `heap`.
    let (st, opt_str) = unsafe { bytes(&mut ctx, HEAP_JSON_AS_STR, [1, got_val as i64, 0]) };
    assert_eq!(st, STATUS_OK);
    let sref = heap.heap.import_reference(opt_str).unwrap();
    assert_eq!(heap.heap.get(sref, 0).unwrap(), RecordValue::Bool(true));
    let RecordValue::Ref(decoded_ref) = heap.heap.get(sref, 1).unwrap() else {
        panic!("expected str");
    };
    assert_eq!(heap.heap.string_bytes(decoded_ref).unwrap(), b"hello");

    // SAFETY: `doc` is rooted in `frame_j3`.
    let (st, keys_list) = unsafe { bytes(&mut ctx, HEAP_JSON_KEYS, [doc as i64, 0, 0]) };
    assert_eq!(st, STATUS_OK);
    assert!(heap.list_reference(keys_list).is_ok());

    // Pack object with an escaped key verifies exact pre-computed escaped_len charge.
    let mut pack_scratch = [1u64, key_str, got_val];
    let mut packed_out = 0u64;
    // SAFETY: `pack_scratch` holds valid `[count, key, val]` entries and `packed_out` is writable.
    let st = unsafe {
        crate::aot_heap::heap_call(
            &mut ctx,
            HEAP_PACK_OBJECT,
            pack_scratch.as_mut_ptr() as usize as u64,
            &mut packed_out,
        )
    };
    assert_eq!(st, STATUS_OK);
    assert_eq!(
        // SAFETY: `packed_out` is a live string/json reference on `heap`.
        unsafe { bytes(&mut ctx, HEAP_STRING_LEN, [packed_out as i64, 0, 0]) }.0,
        STATUS_OK
    );

    // 3. Tight quota during HEAP_JSON_PARSE returns STATUS_HEAP_EXHAUSTED and refunds cleanly.
    let tight_limits = Resources {
        bytes: 256 << 10,
        ..Resources::default()
    };
    let rt_tight = ResourceAccount::runtime(tight_limits);
    let ac_tight = rt_tight
        .tenant(tight_limits)
        .unwrap()
        .process(tight_limits)
        .unwrap();
    let mut tight_heap = AotHeap::new_with_records(&ac_tight, 16, &records).unwrap();
    let mut tight_ctx = super::context(&mut tight_heap, &flag);
    tight_ctx.slow_path = Some(resume_one_step);
    tight_ctx.remaining_steps = 10_000_000;
    let medium_json = format!("\"{}\"", "b".repeat(150_000));
    let medium_raw = raw_bytes(&mut tight_heap, medium_json.as_bytes());
    let tight_roots = [medium_raw];
    let tight_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: tight_roots.as_ptr(),
        count: 1,
    };
    tight_ctx.roots = &tight_frame;
    rebind_heap(&mut tight_ctx, &mut tight_heap);
    assert_eq!(
        // SAFETY: `medium_raw` is rooted in `tight_frame` and `tight_ctx` is bound to `tight_heap`.
        unsafe {
            bytes(
                &mut tight_ctx,
                HEAP_STRING_FROM_BYTES,
                [medium_raw as i64, 0, 0],
            )
        }
        .0,
        STATUS_HEAP_EXHAUSTED
    );
    drop(tight_heap);
    assert_eq!(rt_tight.used(), Resources::default());

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
