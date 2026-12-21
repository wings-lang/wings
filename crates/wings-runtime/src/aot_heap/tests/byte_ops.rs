use super::*;

#[test]
fn byte_calls_keep_source_live_through_every_copy_checkpoint_and_validate_shape() {
    use wings_abi::{
        HEAP_BYTE_AT, HEAP_BYTES_LEN, HEAP_FILL_BYTES, HEAP_REPLACE_BYTE, STATUS_INVALID_BYTES,
    };
    let (runtime, mut heap) = fixture(4);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [65536, 255, 0]) };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
        .unwrap();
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
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTES_LEN, [replaced as i64, 0, 0]) },
        (STATUS_OK, 65536)
    );
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [replaced as i64, 32768, 0]) },
        (STATUS_OK, 7)
    );
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [original as i64, 32768, 0]) },
        (STATUS_OK, 255)
    );
    let baseline = runtime.used();
    for (operation, arguments) in [
        (HEAP_FILL_BYTES, [-1, 0, 0]),
        (HEAP_FILL_BYTES, [65537, 0, 0]),
        (HEAP_FILL_BYTES, [0, -1, 0]),
        (HEAP_FILL_BYTES, [1, 256, 0]),
        (HEAP_BYTE_AT, [original as i64, -1, 0]),
        (HEAP_BYTE_AT, [original as i64, 65536, 0]),
        (HEAP_REPLACE_BYTE, [original as i64, 0, -1]),
        (HEAP_REPLACE_BYTE, [original as i64, 0, 256]),
    ] {
        assert_eq!(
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
    assert_eq!(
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
            assert_eq!(
                unsafe { bytes(&mut context, operation, arguments) },
                (STATUS_BUDGET_EXHAUSTED, 79)
            );
            assert_eq!(runtime.used(), baseline);
            assert_eq!(heap.stats().allocated, 1);
        }
        flag.store(1, std::sync::atomic::Ordering::SeqCst);
        context.remaining_steps = 4096;
        assert_eq!(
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
            let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [16, 0, 0]) };
            assert_eq!(status, STATUS_OK);
            heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
                .unwrap();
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
            assert_eq!(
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
        let (status, original) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [length, 255, 0]) };
        assert_eq!(status, STATUS_OK);
        heap.commit_typed(wings_abi::ValueType::BytesRef, original as i64)
            .unwrap();
        let baseline = runtime.used();
        for offset in [i64::MIN, -1, length.saturating_sub(7), length, i64::MAX] {
            for operation in [HEAP_READ_I64_BE, HEAP_REPLACE_I64_BE] {
                assert_eq!(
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
    let (status, empty) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [0, 0, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTES_LEN, [empty as i64, 0, 0]) },
        (STATUS_OK, 0)
    );
    assert_eq!(
        unsafe { bytes(&mut context, HEAP_BYTE_AT, [empty as i64, 0, 0]) },
        (STATUS_INVALID_BYTES, 79)
    );
    assert_eq!(runtime.used(), baseline);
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
    let (status, stale) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 1, 0]) };
    assert_eq!(status, STATUS_OK);
    let (status, current) = unsafe { bytes(&mut context, HEAP_FILL_BYTES, [512, 2, 0]) };
    assert_eq!(status, STATUS_OK);
    assert_ne!(stale, current);
    assert_eq!(heap.stats().collections, 1);
    assert_eq!(heap.stats().allocated, 1);
    heap.commit_typed(wings_abi::ValueType::BytesRef, current as i64)
        .unwrap();
    let full = runtime.used();
    assert_eq!(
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
