use super::*;
use crate::message_values::{TypedBuffer, TypedValue};
use std::sync::atomic::AtomicU32;
use wings_abi::{HEAP_CONCAT_BYTES, HEAP_MAP_CONTAINS, HEAP_MAP_EMPTY, HEAP_MAP_GET, HEAP_MAP_SET};

#[test]
fn dormant_heap_keeps_state_generation_and_prepaid_quota_until_exit() {
    let (runtime, mut heap) = fixture(32);
    let layout = heap.named_layout(0).unwrap();
    let state = heap.heap.allocate(layout, &[RecordValue::Int(42)]).unwrap();
    heap.set_committed_ref(Some(state));
    let used = runtime.used();
    let stats = heap.stats();
    let held = runtime
        .reserve_bytes(runtime.limit().bytes - used.bytes)
        .unwrap();
    assert!(heap.park().is_none());
    assert_eq!(heap.heap.get(state, 0).unwrap(), RecordValue::Int(42));
    drop(held);
    for _ in 0..4 {
        let mut dormant = heap.park().unwrap();
        let account = heap.account().clone();
        let layouts = heap.heap.shared_layouts_arc();
        drop(heap);
        assert_eq!(runtime.used(), used);
        heap = AotHeap::resume(&mut dormant, &account, &layouts).unwrap();
        assert_eq!(heap.committed_ref(), Some(state));
        assert_eq!(heap.heap.get(state, 0).unwrap(), RecordValue::Int(42));
        assert_eq!(heap.stats(), stats);
        assert_eq!(runtime.used(), used);
    }
    let account = heap.account().clone();
    let mut dormant = heap.park().unwrap();
    dormant.release(&account);
    drop((heap, dormant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn charge_breakdown_survives_park_resume_and_release() {
    let (runtime, mut heap) = fixture(32);
    let layout = heap.named_layout(0).unwrap();
    let state = heap.heap.allocate(layout, &[RecordValue::Int(42)]).unwrap();
    heap.set_committed_ref(Some(state));
    let before = heap.charge_breakdown();
    assert_eq!(before.total_bytes(), heap.stats().charged_bytes);
    assert_eq!(before.table_charged_bytes, heap.stats().charged_bytes);
    assert_eq!(before.overflow_charged_bytes, 0);
    assert_eq!(before.buffer_charged_bytes, 0);
    assert_eq!(before.map_charged_bytes, 0);
    assert_eq!(before.spare_buffer_charged_bytes, 0);

    let used = runtime.used();
    for _ in 0..2 {
        let mut dormant = heap.park().unwrap();
        let account = heap.account().clone();
        let layouts = heap.heap.shared_layouts_arc();
        drop(heap);
        assert_eq!(runtime.used(), used);
        heap = AotHeap::resume(&mut dormant, &account, &layouts).unwrap();
        assert_eq!(heap.charge_breakdown(), before);
        assert_eq!(heap.stats().charged_bytes, before.total_bytes());
        assert_eq!(runtime.used(), used);
    }
    let account = heap.account().clone();
    let mut dormant = heap.park().unwrap();
    dormant.release(&account);
    drop((heap, dormant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slice_reads_preserve_offsets_without_allocating_or_polling() {
    let (runtime, mut heap) = fixture(8);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;
    let bytes = crate::heap::encode_int_slice(&[99, -2, 3, i64::MIN, 5]);
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots; `[1..4]` is in `bytes`.
    let list =
        unsafe { shared_transfer::import_shared_int_slice(&mut context, bytes, 1, 3) }.unwrap();
    let mut tail = 0;
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; `list` is live and `tail` is writable.
        unsafe { heap_call(&mut context, HEAP_TAIL_INTS, list, &mut tail) },
        STATUS_OK
    );
    let initial = heap.stats().allocated;
    let steps = context.remaining_steps;
    rebind_heap(&mut context, &mut heap);
    for (reference, offset, value) in [(list, 0, -2), (tail, 0, 3), (tail, 1, i64::MIN)] {
        let mut output = offset;
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` and `output` is a valid stack slot.
            unsafe {
                heap_call(
                    &mut context,
                    wings_abi::HEAP_INT_SLICE_AT,
                    reference,
                    &mut output,
                )
            },
            STATUS_OK
        );
        assert_eq!(output as i64, value);
    }
    for (reference, offset) in [(list, 3), (tail, 2), (tail, u64::MAX), (0, 0)] {
        let mut output = offset;
        assert_eq!(
            // SAFETY: `context` is bound to `heap`; out-of-range offsets fail validation cleanly.
            unsafe {
                heap_call(
                    &mut context,
                    wings_abi::HEAP_INT_SLICE_AT,
                    reference,
                    &mut output,
                )
            },
            STATUS_INVALID_ROOT
        );
        assert_eq!(output, offset);
    }
    assert_eq!(heap.stats().allocated, initial);
    assert_eq!(context.remaining_steps, steps);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn json_text_keeps_unicode_scalar_count_across_chunk_boundaries() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 8).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);
    ctx.slow_path = Some(resume_one_step);
    let text = format!("\"{}中文\"", "a".repeat(254));
    // SAFETY: `ctx` is bound to live `heap` with valid `flag` and null roots.
    let mut hctx = unsafe { HeapContext::new(&mut ctx) }.unwrap();
    let encoded = hctx.allocate_string_slice(text.as_bytes()).unwrap();
    let reference = heap.heap.import_reference(encoded).unwrap();
    assert_eq!(
        heap.heap.string_view(reference).unwrap(),
        (text.as_bytes(), text.chars().count())
    );
}
#[test]
fn json_scans_obey_partial_budgets_and_preserve_roots_during_collection() {
    use wings_abi::STATUS_BUDGET_EXHAUSTED;

    let (_, mut heap) = named_fixture(&[]);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;
    let text = format!(r#"{{"first":"{}","second":2}}"#, "a".repeat(4096));
    // SAFETY: `context` is bound to live `heap` with valid `flag` and null roots.
    let input = unsafe { HeapContext::new(&mut context) }
        .unwrap()
        .allocate_string_slice(text.as_bytes())
        .unwrap();
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: &input,
        count: 1,
    };
    context.roots = &frame;
    for (operation, arguments) in [
        (wings_abi::HeapOp::JsonLen, [input as i64, 0, 0]),
        (wings_abi::HeapOp::JsonParse, [0, input as i64, 0]),
    ] {
        context.slice_remaining = 1;
        context.remaining_steps = 2;
        let result = {
            // SAFETY: `context` is bound to live `heap` with `input` rooted in `frame`.
            let mut hctx = unsafe { HeapContext::new(&mut context) }.unwrap();
            json_ops::json_call(&mut hctx, operation, arguments)
        };
        assert_eq!(result, Err(STATUS_BUDGET_EXHAUSTED));
        assert_eq!(context.remaining_steps, 0);
        assert!(std::ptr::eq(context.roots, &frame));
    }
    context.remaining_steps = 4096;
    let encoded = {
        // SAFETY: `context` is bound to live `heap` with `input` rooted in `frame`.
        let mut hctx = unsafe { HeapContext::new(&mut context) }.unwrap();
        json_ops::json_call(&mut hctx, wings_abi::HeapOp::JsonKeys, [input as i64, 0, 0]).unwrap()
    };
    assert!(std::ptr::eq(context.roots, &frame));
    let mut list = heap.heap.import_reference(encoded).unwrap();
    for expected in ["first", "second"] {
        let RecordValue::Ref(key) = heap.heap.get(list, 0).unwrap() else {
            panic!("missing key")
        };
        assert_eq!(heap.heap.string_bytes(key).unwrap(), expected.as_bytes());
        let RecordValue::Ref(next) = heap.heap.get(list, 1).unwrap() else {
            panic!("missing tail")
        };
        list = next;
    }
}

#[test]
fn json_payload_survives_collection_between_text_and_optional_record() {
    use wings_abi::{HEAP_JSON_PARSE, RecordSchema, ValueType};

    let (_, mut heap) = named_fixture(&[RecordSchema {
        name: "$Opt$json".into(),
        fields: vec![
            ("present".into(), ValueType::Bool),
            ("value".into(), ValueType::JsonRef),
        ],
    }]);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;
    for _ in 0..14 {
        // SAFETY: `context` is bound to live `heap` with valid `flag` and null roots.
        unsafe { HeapContext::new(&mut context) }
            .unwrap()
            .allocate_string_slice(b"garbage")
            .unwrap();
    }
    // SAFETY: `context` is bound to live `heap` with valid `flag` and null roots.
    let input = unsafe { HeapContext::new(&mut context) }
        .unwrap()
        .allocate_string_slice(b"[42]")
        .unwrap();
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: &input,
        count: 1,
    };
    context.roots = &frame;
    // SAFETY: `context` is bound to `heap` with `input` rooted in `frame`.
    let (status, encoded) = unsafe { bytes(&mut context, HEAP_JSON_PARSE, [0, input as i64, 0]) };
    assert_eq!(status, STATUS_OK);
    assert!(std::ptr::eq(context.roots, &frame));
    let optional = heap.heap.import_reference(encoded).unwrap();
    let RecordValue::Ref(payload) = heap.heap.get(optional, 1).unwrap() else {
        panic!("missing JSON payload");
    };
    assert_eq!(heap.heap.string_bytes(payload).unwrap(), b"[42]");
}

fn export_one(context: &mut ScalarContext, source: u64) -> TypedValue {
    let mut list = 0;
    assert_eq!(
        // SAFETY: Caller passes a valid `context` bound to an `AotHeap`; `list` is writable.
        unsafe { heap_call(context, wings_abi::HEAP_EMPTY_INTS, 0, &mut list) },
        STATUS_OK
    );
    assert_eq!(
        // SAFETY: `context` is valid; `source` is a live handle and `list` holds an empty list.
        unsafe { heap_call(context, wings_abi::HEAP_PREPEND_REF, source, &mut list) },
        STATUS_OK
    );
    // SAFETY: `context` is bound to an `AotHeap` and `list` is a live 1-element list root.
    let TypedValue::List(mut items) =
        unsafe { export_typed_list_root(context, list as i64, STATUS_INVALID_ROOT) }.unwrap()
    else {
        panic!()
    };
    items.pop().unwrap()
}

#[test]
fn typed_buffers_share_backing_across_heaps_and_preserve_character_counts() {
    for is_string in [false, true] {
        let (sender_runtime, mut sender) = fixture(16);
        let (receiver_runtime, mut receiver) = fixture(16);
        let control = AtomicU32::new(0);
        let mut send = context(&mut sender, &control);
        send.slice_remaining = 4096;
        let text = "中文".repeat(128);
        let source = if is_string {
            // SAFETY: `send` is bound to `sender`; `text` bytes stay live for the call.
            let (status, source) = unsafe {
                bytes(
                    &mut send,
                    wings_abi::HEAP_STRING_LITERAL,
                    [text.as_ptr() as usize as i64, text.len() as i64, 0],
                )
            };
            assert_eq!(status, STATUS_OK);
            source
        } else {
            let s = raw_bytes(&mut sender, text.as_bytes());
            rebind_heap(&mut send, &mut sender);
            s
        };
        let value = export_one(&mut send, source);
        let TypedValue::Buffer(TypedBuffer::Shared(data, chars)) = &value else {
            panic!()
        };
        assert_eq!(*chars, is_string.then_some(256));
        let original = sender.heap.import_reference(source).unwrap();
        let address = data.as_ptr();
        assert_eq!(
            transfer::message_buffer_meta(&sender, original, is_string)
                .unwrap()
                .0
                .as_ptr(),
            address
        );
        drop(sender);
        assert_eq!(sender_runtime.used(), Resources::default());
        let mut receive = context(&mut receiver, &control);
        receive.slice_remaining = 4096;
        let ty = if is_string {
            wings_abi::ValueType::StringRef
        } else {
            wings_abi::ValueType::BytesRef
        };
        // SAFETY: `receive` is bound to `receiver` with valid `control` and null roots.
        let encoded =
            unsafe { typed_transfer::import_typed_value(&mut receive, &value, ty, 0) }.unwrap();
        drop(value);
        let imported = receiver.heap.import_reference(encoded as u64).unwrap();
        let (data, chars) = transfer::message_buffer_meta(&receiver, imported, is_string).unwrap();
        assert_eq!(data.as_ptr(), address);
        assert_eq!(data, text.as_bytes());
        assert_eq!(chars, is_string.then_some(256));
        drop(receiver);
        assert_eq!(receiver_runtime.used(), Resources::default());
    }
}

#[test]
fn typed_bytes_with_pending_undo_are_copied() {
    let (runtime, mut heap) = fixture(16);
    let source = raw_bytes(&mut heap, &[19; 1024]);
    let reference = heap.heap.import_reference(source).unwrap();
    heap.record_byte_undo(reference, 0, 1, [3; 8]);
    let control = AtomicU32::new(0);
    let mut send = context(&mut heap, &control);
    send.slice_remaining = 4096;
    let value = export_one(&mut send, source);
    heap.rollback_byte_undos();
    assert_eq!(heap.heap.bytes(reference).unwrap()[0], 3);
    assert_eq!(
        value,
        TypedValue::Buffer(TypedBuffer::Bytes(vec![19; 1024]))
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn empty_concat_shares_large_backing_in_both_orders() {
    let (runtime, mut heap) = fixture(8);
    heap.heap.grow().unwrap();
    let source = raw_bytes(&mut heap, &[17; 2048]);
    let empty = raw_bytes(&mut heap, &[]);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;
    let original = heap.heap.import_reference(source).unwrap();
    let backing = heap.heap.bytes(original).unwrap().as_ptr();
    for (left, right) in [(source, empty), (empty, source)] {
        rebind_heap(&mut context, &mut heap);
        // SAFETY: `context` is freshly bound to `heap` with live `source` and `empty` handles.
        let (status, result) = unsafe {
            bytes(
                &mut context,
                HEAP_CONCAT_BYTES,
                [left as i64, right as i64, 0],
            )
        };
        assert_eq!(status, STATUS_OK);
        assert_ne!(result, source);
        let view = heap.heap.import_reference(result).unwrap();
        let data = heap.heap.bytes(view).unwrap();
        assert_eq!(data.as_ptr(), backing);
        assert_eq!(data, &[17; 2048]);
    }
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn scalar_map_reads_respect_versions_and_distinguish_missing_from_zero() {
    let (runtime, mut heap) = fixture(8);
    heap.heap.grow().unwrap();
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;
    let mut empty = 0;
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with valid `flag` and writable `empty`.
        unsafe { heap_call(&mut context, HEAP_MAP_EMPTY, 0, &mut empty) },
        STATUS_OK
    );
    let call = |context: &mut ScalarContext, heap: &mut AotHeap, operation, map: u64, value| {
        rebind_heap(context, heap);
        // SAFETY: `context` is freshly bound to `heap` with valid `flag` and null roots.
        unsafe { bytes(context, operation, [map as i64, -7, value]) }
    };
    let (status, first) = call(&mut context, &mut heap, HEAP_MAP_SET, empty, 0);
    assert_eq!(status, STATUS_OK);
    let (status, second) = call(&mut context, &mut heap, HEAP_MAP_SET, first, 42);
    assert_eq!(status, STATUS_OK);
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_CONTAINS, empty, 0),
        (STATUS_OK, 0)
    );
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_GET, empty, 0).0,
        STATUS_INVALID_ROOT
    );
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_CONTAINS, first, 0),
        (STATUS_OK, 1)
    );
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_GET, first, 0),
        (STATUS_OK, 0)
    );
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_GET, second, 0),
        (STATUS_OK, 42)
    );
    let replace = HEAP_MAP_SET | wings_abi::HEAP_OP_INPLACE_FLAG;
    assert_eq!(
        call(&mut context, &mut heap, replace, second, 77),
        (STATUS_OK, second)
    );
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_GET, second, 0),
        (STATUS_OK, 77)
    );
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_GET, first, 0),
        (STATUS_OK, 0)
    );
    let reference = heap.heap.import_reference(second).unwrap();
    let snapshot = heap.heap.map(reference).unwrap().snapshot();
    let (status, third) = call(&mut context, &mut heap, replace, second, 88);
    assert_eq!(status, STATUS_OK);
    assert_ne!(third, second);
    assert_eq!(snapshot.entry_at(0).unwrap().value, 77);
    heap.heap.pin_shared(reference);
    drop(snapshot);
    assert_ne!(call(&mut context, &mut heap, replace, second, 99).1, second);
    assert_eq!(
        call(&mut context, &mut heap, HEAP_MAP_GET, second, 0),
        (STATUS_OK, 77)
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn wide_state_template_materializes_large_overflow_slab() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    for field_count in [16usize, wings_abi::MAX_RECORD_FIELDS] {
        let fields = (0..field_count)
            .map(|index| (format!("f{index}"), wings_abi::ValueType::Int))
            .collect();
        let records = [wings_abi::RecordSchema {
            name: "$State".into(),
            fields,
        }];
        let shared =
            crate::aot_heap::SharedAotLayouts::build(wings_abi::SchemaSet::records_only(&records))
                .unwrap();
        let mut source = AotHeap::new_with_shared_layouts(&account, 32, &shared).unwrap();
        let layout = source.named_layout(0).unwrap();
        let values: Vec<_> = (0..field_count)
            .map(|index| RecordValue::Int(index as i64 * 10))
            .collect();
        let state = source.heap.allocate(layout, &values).unwrap();
        source.set_committed_ref(Some(state));
        let mut dormant = source.park().unwrap();
        let template = crate::heap::InitHeapTemplate::from_dormant(&dormant);
        dormant.disarm_refund();
        drop((source, dormant));

        let restored = AotHeap::materialize_template(&template, &account, &shared, 32).unwrap();
        let state = restored.committed_ref().unwrap();
        for index in 0..field_count {
            assert_eq!(
                restored.heap.get(state, index).unwrap(),
                RecordValue::Int(index as i64 * 10)
            );
        }
        drop(restored);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn init_heap_template_materializes_independent_heaps_and_refunds_quota() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let records = [wings_abi::RecordSchema {
        name: "$State".into(),
        fields: vec![("value".into(), wings_abi::ValueType::Int)],
    }];
    let shared =
        crate::aot_heap::SharedAotLayouts::build(wings_abi::SchemaSet::records_only(&records))
            .unwrap();
    let mut source = AotHeap::new_with_shared_layouts(&account, 32, &shared).unwrap();
    let layout = source.named_layout(0).unwrap();
    let state = source
        .heap
        .allocate(layout, &[RecordValue::Int(42)])
        .unwrap();
    source.set_committed_ref(Some(state));
    let mut dormant = source.park().unwrap();
    let template = crate::heap::InitHeapTemplate::from_dormant(&dormant);
    dormant.disarm_refund();
    drop((source, dormant));

    let charged = runtime.used().bytes;
    assert_eq!(charged, template.prepaid_bytes());

    let mut first = AotHeap::materialize_template(&template, &account, &shared, 32).unwrap();
    assert_eq!(runtime.used().bytes, charged);
    let state = first.committed_ref().unwrap();
    assert_eq!(first.heap.get(state, 0).unwrap(), RecordValue::Int(42));

    let reserve = account.reserve_bytes(template.prepaid_bytes()).unwrap();
    let _ = reserve.into_raw_bytes();
    let second = AotHeap::materialize_template(&template, &account, &shared, 32).unwrap();
    let state2 = second.committed_ref().unwrap();
    assert_eq!(second.heap.get(state2, 0).unwrap(), RecordValue::Int(42));

    // Mutating one materialized heap does not affect the template or the other heap.
    let first_layout = first.named_layout(0).unwrap();
    let replacement = first
        .heap
        .allocate(first_layout, &[RecordValue::Int(99)])
        .unwrap();
    first.set_committed_ref(Some(replacement));
    assert_eq!(
        first.heap.get(replacement, 0).unwrap(),
        RecordValue::Int(99)
    );
    assert_eq!(second.heap.get(state2, 0).unwrap(), RecordValue::Int(42));

    drop((first, second));
    assert_eq!(runtime.used(), Resources::default());
}

#[cfg(feature = "transfer-probe")]
#[test]
fn map_inplace_probe_counts_failure_reasons_and_depths() {
    let (runtime, mut heap) = fixture(64);
    heap.heap.grow().unwrap();
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 1 << 20;
    let mut empty = 0;
    assert_eq!(
        // SAFETY: `context` is bound to `heap` with valid `flag` and writable `empty`.
        unsafe { heap_call(&mut context, HEAP_MAP_EMPTY, 0, &mut empty) },
        STATUS_OK
    );
    let replace = HEAP_MAP_SET | wings_abi::HEAP_OP_INPLACE_FLAG;
    let call = |context: &mut ScalarContext,
                heap: &mut AotHeap,
                operation,
                map: u64,
                key: i64,
                value: i64| {
        rebind_heap(context, heap);
        // SAFETY: `context` is freshly bound to `heap` with valid `flag` and null roots.
        unsafe { bytes(context, operation, [map as i64, key, value]) }
    };

    let before = crate::map_probe_stats();
    let (status, first) = call(&mut context, &mut heap, HEAP_MAP_SET, empty, 0, 0);
    assert_eq!(status, STATUS_OK);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_not_requested_count - before.map_inplace_not_requested_count >= 1);
    assert!(after.map_set_count - before.map_set_count >= 1);

    let before = crate::map_probe_stats();
    let (status, second) = call(&mut context, &mut heap, replace, empty, 0, 1);
    assert_eq!(status, STATUS_OK);
    assert_ne!(second, empty);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_missing_key_count - before.map_inplace_missing_key_count >= 1);

    let before = crate::map_probe_stats();
    let (status, same) = call(&mut context, &mut heap, replace, first, 0, 42);
    assert_eq!(status, STATUS_OK);
    assert_eq!(same, first);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_success_count - before.map_inplace_success_count >= 1);
    assert!(after.map_inplace_full_success_count - before.map_inplace_full_success_count >= 1);

    let first_ref = heap.heap.import_reference(first).unwrap();
    heap.set_committed_ref(Some(first_ref));
    let before = crate::map_probe_stats();
    let (status, third) = call(&mut context, &mut heap, replace, first, 0, 77);
    assert_eq!(status, STATUS_OK);
    assert_ne!(third, first);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_committed_count - before.map_inplace_committed_count >= 1);
    heap.set_committed_ref(None);

    let third_ref = heap.heap.import_reference(third).unwrap();
    heap.heap.pin_shared(third_ref);
    let before = crate::map_probe_stats();
    let (status, fourth) = call(&mut context, &mut heap, replace, third, 0, 88);
    assert_eq!(status, STATUS_OK);
    assert_ne!(fourth, third);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_slot_shared_count - before.map_inplace_slot_shared_count >= 1);

    let fourth_ref = heap.heap.import_reference(fourth).unwrap();
    let snapshot = heap.heap.map(fourth_ref).unwrap().snapshot();
    let before = crate::map_probe_stats();
    let (status, fifth) = call(&mut context, &mut heap, replace, fourth, 0, 99);
    assert_eq!(status, STATUS_OK);
    assert_ne!(fifth, fourth);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_root_shared_count - before.map_inplace_root_shared_count >= 1);
    assert!(after.map_inplace_shared_depth[0] - before.map_inplace_shared_depth[0] >= 1);
    drop(snapshot);

    let before = crate::map_probe_stats();
    let (status, sixth) = call(&mut context, &mut heap, replace, fifth, 999, 1);
    assert_eq!(status, STATUS_OK);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_missing_key_count - before.map_inplace_missing_key_count >= 1);

    let mut branch = sixth;
    for key in 0..20u64 {
        let (status, next) = call(
            &mut context,
            &mut heap,
            HEAP_MAP_SET,
            branch,
            key as i64,
            key as i64 * 10,
        );
        assert_eq!(status, STATUS_OK);
        branch = next;
    }
    let before = crate::map_probe_stats();
    let (status, after_child) = call(&mut context, &mut heap, replace, branch, 12, 1200);
    assert_eq!(status, STATUS_OK);
    assert_eq!(after_child, branch);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_success_count - before.map_inplace_success_count >= 1);
    assert!(
        after.map_inplace_partial_success_count - before.map_inplace_partial_success_count >= 1
    );
    assert!(
        after.map_inplace_reused_ancestor_count - before.map_inplace_reused_ancestor_count >= 1
    );
    assert!(after.map_inplace_copied_node_count - before.map_inplace_copied_node_count >= 1);
    assert!(after.map_inplace_child_shared_count - before.map_inplace_child_shared_count >= 1);
    assert!(after.map_inplace_shared_depth[1] - before.map_inplace_shared_depth[1] >= 1);

    let layout = heap.named_layout(0).unwrap();
    let record = heap
        .heap
        .allocate(layout, &[RecordValue::Int(42)])
        .unwrap()
        .encoded();
    let before = crate::map_probe_stats();
    let (status, _) = call(&mut context, &mut heap, replace, record, 0, 1);
    assert_eq!(status, STATUS_INVALID_ROOT);
    let after = crate::map_probe_stats();
    assert!(after.map_inplace_unsupported_count - before.map_inplace_unsupported_count >= 1);

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn heap_call_rejects_unknown_opcodes_illegal_flags_and_dispatches_stdlib_without_panicking() {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 1,
        messages: 1,
        requests: 1,
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 32).unwrap();
    let control = AtomicU32::new(0);
    let mut context = ScalarContext {
        control: &control,
        remaining_steps: 1000,
        slice_remaining: 1000,
        slow_path: None,
        data: std::ptr::null_mut(),
        stack_limit: 0,
        roots: std::ptr::null(),
        heap_call: Some(heap_call),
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
    let mut out = 0u64;
    let args = [1.5f64.to_bits() as i64, 0, 0];
    let args_ptr = args.as_ptr() as usize as u64;

    // Unknown opcodes, reserved 0/1, illegal inplace flags, and unknown stdlib IDs
    // all fail closed with STATUS_INVALID_CONTROL without panicking across C ABI.
    for invalid_op in [
        0,
        1,
        69,
        0xFF,
        wings_abi::HEAP_FILL_BYTES | wings_abi::HEAP_OP_INPLACE_FLAG,
        wings_abi::HEAP_COLLECT | wings_abi::HEAP_OP_INPLACE_FLAG,
        wings_abi::HEAP_MAP_GET | wings_abi::HEAP_OP_INPLACE_FLAG,
        wings_abi::HEAP_STDLIB_BASE | wings_abi::HEAP_OP_INPLACE_FLAG,
        wings_abi::HEAP_STDLIB_BASE + 10_000,
        u32::MAX,
    ] {
        // SAFETY: `context` and `out` are valid, aligned pointers for this C ABI test call.
        let status = unsafe { heap_call(&mut context, invalid_op, args_ptr, &mut out) };
        assert_eq!(
            status, STATUS_INVALID_CONTROL,
            "expected STATUS_INVALID_CONTROL for raw heap op {invalid_op:#x}"
        );
    }

    // Valid stdlib extension opcode dispatches cleanly through the extension range.
    let stdlib_op = wings_abi::HEAP_STDLIB_BASE + wings_stdlib::Runtime::FloatIsFinite as u32;
    // SAFETY: `context`, `args_ptr`, and `out` satisfy `FloatIsFinite`'s triple-arg ABI.
    let status = unsafe { heap_call(&mut context, stdlib_op, args_ptr, &mut out) };
    assert_eq!(status, STATUS_OK);
    assert_eq!(out, 1);

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn hibernate_compacts_high_slot_string_ref_map_and_restores_across_gc() {
    use wings_abi::ValueType;

    let (runtime, mut heap) = fixture(512);
    let account = heap.account().clone();

    let leaf = heap.named_layout(0).unwrap();
    for i in 0..400i64 {
        heap.heap.allocate(leaf, &[RecordValue::Int(i)]).unwrap();
    }
    assert_eq!(heap.stats().capacity, 512);

    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);
    ctx.slice_remaining = 4096;
    let mut empty_map = 0u64;
    let map_flags =
        u64::from(crate::heap::map::MAP_FLAG_KEY_STR | crate::heap::map::MAP_FLAG_VAL_REF);
    rebind_heap(&mut ctx, &mut heap);
    assert_eq!(
        // SAFETY: `ctx` is freshly bound to `heap` with writable `empty_map`.
        unsafe { heap_call(&mut ctx, HEAP_MAP_EMPTY, map_flags, &mut empty_map) },
        STATUS_OK
    );

    let key_ref = {
        let mut raw = heap.heap.prepare_bytes(5).unwrap();
        raw.as_mut_vec().extend_from_slice(b"alpha");
        let mut buf = Some(raw);
        let mut cur = 0;
        loop {
            if let Some(r) = heap
                .heap
                .allocate_string_chunk(&mut buf, 5, &mut cur)
                .unwrap()
            {
                break r;
            }
        }
    };
    let val_ref = heap.heap.allocate(leaf, &[RecordValue::Int(9876)]).unwrap();
    rebind_heap(&mut ctx, &mut heap);
    // SAFETY: `ctx` is freshly bound to `heap` with valid encoded map/key/value arguments.
    let (status, populated_map) = unsafe {
        bytes(
            &mut ctx,
            HEAP_MAP_SET,
            [
                empty_map as i64,
                key_ref.encoded() as i64,
                val_ref.encoded() as i64,
            ],
        )
    };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(ValueType::MapRef(0), populated_map as i64)
        .unwrap();

    // Hibernating should compact the high-slot str->ref map + key + value and shrink 512 -> 8.
    let before_bytes = account.used().bytes;
    heap.hibernate_if_expanded();
    assert!(heap.stats().capacity <= 8, "cap={}", heap.stats().capacity);
    assert!(before_bytes - account.used().bytes >= 15_000);
    let compacted_map = heap.committed_ref().unwrap().encoded();

    // Resume, run an explicit Major GC, and verify content lookup still resolves 9876.
    let mut out = 0u64;
    rebind_heap(&mut ctx, &mut heap);
    assert_eq!(
        // SAFETY: `ctx` is freshly bound to `heap` with committed state rooted.
        unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut out) },
        STATUS_OK
    );
    let probe_key = {
        let mut raw = heap.heap.prepare_bytes(5).unwrap();
        raw.as_mut_vec().extend_from_slice(b"alpha");
        let mut buf = Some(raw);
        let mut cur = 0;
        loop {
            if let Some(r) = heap
                .heap
                .allocate_string_chunk(&mut buf, 5, &mut cur)
                .unwrap()
            {
                break r;
            }
        }
    };
    rebind_heap(&mut ctx, &mut heap);
    // SAFETY: `ctx` is freshly bound to `heap` with valid encoded map and key arguments.
    let (status, found_val) = unsafe {
        bytes(
            &mut ctx,
            HEAP_MAP_GET,
            [compacted_map as i64, probe_key.encoded() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let found_ref = heap.heap.import_reference(found_val).unwrap();
    assert_eq!(heap.heap.get(found_ref, 0).unwrap(), RecordValue::Int(9876));

    drop((heap, account));
    assert_eq!(runtime.used(), Resources::default());
}
