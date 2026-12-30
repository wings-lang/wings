use super::*;
use crate::{ResourceAccount, Resources};

fn limits(bytes: u64) -> Resources {
    Resources {
        bytes,
        ..Resources::default()
    }
}

#[test]
fn typed_buffers_compare_by_content_and_logical_type() {
    assert!(std::mem::size_of::<TypedValue>() <= 32);
    let data = crate::heap::SharedBytes::from_slice(b"abc");
    let bytes = TypedBuffer::Shared(data.clone(), None);
    let text = TypedBuffer::Shared(data, Some(3));
    assert_eq!(bytes, TypedBuffer::Bytes(b"abc".to_vec()));
    assert_eq!(text, TypedBuffer::String("abc".into()));
    assert_ne!(bytes, text);
}

#[test]
fn typed_reply_shares_nested_storage_and_charge_until_last_delivery() {
    let budget = limits(1 << 20);
    let runtime = ResourceAccount::runtime(budget);
    let account = runtime.tenant(budget).unwrap().process(budget).unwrap();
    let data = vec![7; 4096];
    let original = data.as_ptr();
    let value = TypedValue::List(vec![TypedValue::Buffer(TypedBuffer::Bytes(data))]);
    let reply = TypedListReply::new(&account, value).unwrap();
    let charged = account.used();
    let delivery = reply.into_payload(2);
    let shifted = delivery.shift(3);
    drop(delivery);
    assert_eq!(shifted.mask(), 1 << 5);
    assert!(shifted.get(2).is_none());
    let Some(TypedValue::List(items)) = shifted.get(5) else {
        panic!()
    };
    let TypedValue::Buffer(bytes) = &items[0] else {
        panic!()
    };
    assert_eq!(bytes.data().as_ptr(), original);
    assert_eq!(account.used(), charged);
    drop(shifted);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn byte_segments_require_canonical_schema_capacity_and_a_live_charge() {
    let runtime = ResourceAccount::runtime(limits(1 << 20));
    let mut payload = BytePayload::new(&runtime, 5, MAX_MESSAGE_BYTES).unwrap();
    payload.data.resize(MAX_MESSAGE_BYTES, 17);
    let arguments = [
        ListPayload::encode(0, 32768),
        1,
        ListPayload::encode(32768, 32768),
    ];
    assert!(payload.valid(&arguments, 5));
    assert_eq!(runtime.used().bytes, MAX_MESSAGE_BYTES as u64);
    for mask in [0, 1, 4, 7, 8, u64::MAX] {
        assert!(!payload.valid(&arguments, mask));
    }
    for invalid in [
        [
            ListPayload::encode(1, 32768),
            1,
            ListPayload::encode(32768, 32768),
        ],
        [
            ListPayload::encode(0, 32768),
            1,
            ListPayload::encode(32767, 32769),
        ],
        [
            ListPayload::encode(0, 32768),
            1,
            ListPayload::encode(32769, 32767),
        ],
        [
            ListPayload::encode(0, 32768),
            1,
            ListPayload::encode(32768, 32769),
        ],
        [ListPayload::encode(0, 32768), 1, -1],
    ] {
        assert!(!payload.valid(&invalid, 5));
    }
    payload.data.pop();
    assert!(!payload.valid(&arguments, 5));
    assert!(BytePayload::new(&runtime, 1, MAX_MESSAGE_BYTES + 1).is_err());
    assert!(BytePayload::new(&runtime, 0, 0).is_err());
    let empty = BytePayload::new(&runtime, 1 << 63, 0).unwrap();
    assert!(empty.valid(&[0; 64], 1 << 63));
    assert!(!empty.valid(&[0; 63], 1 << 63));
    assert!(BytePayload::default().valid(&[], 0));
    drop((empty, payload));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn byte_payload_admission_rejects_each_level_before_allocation() {
    for restricted in 0..3 {
        let runtime = ResourceAccount::runtime(limits(if restricted == 0 { 7 } else { 16 }));
        let tenant = runtime
            .tenant(limits(if restricted == 1 { 7 } else { 16 }))
            .unwrap();
        let process = tenant
            .process(limits(if restricted == 2 { 7 } else { 16 }))
            .unwrap();
        assert!(BytePayload::new(&process, 1, 8).is_err());
        assert_eq!(process.used(), Resources::default());
        assert_eq!(tenant.used(), Resources::default());
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn byte_payload_transfers_only_net_capacity_and_failure_preserves_source() {
    let runtime = ResourceAccount::runtime(limits(8));
    let source_tenant = runtime.tenant(limits(8)).unwrap();
    let source = source_tenant.process(limits(8)).unwrap();
    let target_tenant = runtime.tenant(limits(8)).unwrap();
    let target = target_tenant.process(limits(8)).unwrap();
    let restricted = target_tenant.process(limits(7)).unwrap();
    let other_runtime = ResourceAccount::runtime(limits(8));
    let mut payload = BytePayload::new(&source, 1, 8).unwrap();
    payload.data.extend_from_slice(b"abcdefgh");
    for rejected in [&restricted, &other_runtime] {
        assert!(payload.transfer(rejected).is_err());
        assert_eq!(source.used().bytes, 8);
        assert_eq!(source_tenant.used().bytes, 8);
        assert_eq!(target_tenant.used().bytes, 0);
        assert_eq!(runtime.used().bytes, 8);
    }
    payload.transfer(&target).unwrap();
    assert_eq!(source.used().bytes, 0);
    assert_eq!(source_tenant.used().bytes, 0);
    assert_eq!(target.used().bytes, 8);
    assert_eq!(target_tenant.used().bytes, 8);
    assert_eq!(runtime.used().bytes, 8);
    assert!(payload.valid(&[ListPayload::encode(0, 8)], 1));
    drop((source, source_tenant));
    assert_eq!(runtime.used().bytes, 8);
    drop(payload);
    assert_eq!(runtime.used(), Resources::default());
    assert_eq!(other_runtime.used(), Resources::default());
}

#[test]
fn list_segments_are_canonical_bounded_and_match_the_schema() {
    let mut payload = ListPayload {
        mask: 5,
        ..ListPayload::default()
    };
    payload.values.len = 64;
    let arguments = [ListPayload::encode(0, 40), 9, ListPayload::encode(40, 24)];
    assert!(payload.valid(&arguments, 5));
    for mask in [0, 1, 4, 7, 8, u64::MAX] {
        assert!(!payload.valid(&arguments, mask));
    }
    for malformed in [
        [ListPayload::encode(1, 40), 9, ListPayload::encode(40, 24)],
        [ListPayload::encode(0, 40), 9, ListPayload::encode(39, 25)],
        [ListPayload::encode(0, 40), 9, ListPayload::encode(41, 23)],
        [ListPayload::encode(0, 40), 9, ListPayload::encode(40, 25)],
        [ListPayload::encode(0, 40), 9, -1],
    ] {
        assert!(!payload.valid(&malformed, 5));
    }
    payload.values.len = 65;
    assert!(!payload.valid(&arguments, 5));
    payload.mask = 1 << 63;
    payload.values.len = 0;
    assert!(payload.valid(&[0; 64], 1 << 63));
    assert!(!payload.valid(&[0; 63], 1 << 63));
    payload.mask = 0;
    assert!(payload.valid(&[], 0));
    payload.values.len = 1;
    assert!(!payload.valid(&[], 0));
}

#[test]
fn duplicate_shared_segments_are_billed_once() {
    let runtime = ResourceAccount::runtime(limits(1 << 20));
    let tenant = runtime.tenant(limits(1 << 20)).unwrap();
    let source = tenant.process(limits(1 << 20)).unwrap();

    // Two fields referencing one backing allocation (the promotion path hands
    // out clones of the same SharedBytes) plus one distinct segment.
    let shared = crate::heap::SharedBytes::from_exact_vec(vec![0xAA; 1024]);
    let other = crate::heap::SharedBytes::from_exact_vec(vec![0xBB; 512]);
    let payload = BytePayload::from_mixed_segments(
        &source,
        0b111,
        0,
        0b111,
        3,
        Box::new([
            SharedSegment {
                data: shared.clone(),
                char_len: None,
            },
            SharedSegment {
                data: shared.clone(),
                char_len: None,
            },
            SharedSegment {
                data: other,
                char_len: None,
            },
        ]),
    )
    .unwrap();
    // 1024 for the duplicated backing (once) + 512 + 3 inline bytes.
    assert_eq!(source.used().bytes, (1024 + 512 + 3) as u64);
    drop(payload);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn mixed_shared_and_inline_byte_segments_index_popcnt_and_enforce_invariants() {
    let runtime = ResourceAccount::runtime(limits(1 << 20));
    let tenant = runtime.tenant(limits(1 << 20)).unwrap();
    let source = tenant.process(limits(1 << 20)).unwrap();
    let target = tenant.process(limits(1 << 20)).unwrap();

    let seg_a = crate::heap::SharedBytes::from_exact_vec(vec![0xAA; 1024]);
    let seg_b = crate::heap::SharedBytes::from_exact_vec("😀".repeat(300).into_bytes());
    let ptr_a = seg_a.as_ptr();
    let ptr_b = seg_b.as_ptr();

    // Args: [0] shared bytes(1024), [1] inline str("hi"), [2] scalar(42), [3] shared str(1200, 300 chars)
    let mask = 0b1011;
    let string_mask = 0b1010;
    let shared_mask = 0b1001;
    let mut payload = BytePayload::from_mixed_segments(
        &source,
        mask,
        string_mask,
        shared_mask,
        2,
        Box::new([
            SharedSegment {
                data: seg_a,
                char_len: None,
            },
            SharedSegment {
                data: seg_b,
                char_len: Some(300),
            },
        ]),
    )
    .unwrap();
    payload.data.extend_from_slice(b"hi");
    let args = [
        ListPayload::encode(0, 1024),
        ListPayload::encode(0, 2),
        42,
        ListPayload::encode(0, 1200),
    ];
    assert!(payload.valid(&args, mask));
    assert_eq!(source.used().bytes, (1024 + 2 + 1200) as u64);

    let (got_a, chars_a) = payload.shared_entry_at(0).unwrap();
    assert_eq!(got_a.as_ptr(), ptr_a);
    assert_eq!(chars_a, None);
    assert!(payload.shared_entry_at(1).is_none());
    assert_eq!(payload.segment_slice(1, args[1]), b"hi");
    let (got_b, chars_b) = payload.shared_entry_at(3).unwrap();
    assert_eq!(got_b.as_ptr(), ptr_b);
    assert_eq!(chars_b, Some(300));

    // Non-zero start on shared segment is rejected by `valid`.
    let bad_args = [
        ListPayload::encode(1, 1024),
        ListPayload::encode(0, 2),
        42,
        ListPayload::encode(0, 1200),
    ];
    assert!(!payload.valid(&bad_args, mask));

    payload.transfer(&target).unwrap();
    assert_eq!(source.used().bytes, 0);
    assert_eq!(target.used().bytes, (1024 + 2 + 1200) as u64);
    drop(payload);
    assert_eq!(runtime.used(), Resources::default());
}
