use super::*;

#[test]
fn named_records_reject_same_shape_wrong_tags_and_stale_references() {
    use wings_abi::{RecordSchema, ValueType};
    let rec = |name: &str, ty: ValueType| RecordSchema {
        name: name.into(),
        fields: vec![("value".into(), ty)],
    };
    let records = [
        rec("First", ValueType::Int),
        rec("Second", ValueType::Int),
        rec("Holder", ValueType::RecordRef(0)),
        rec("Flag", ValueType::Bool),
    ];
    let (runtime, mut heap) = named_fixture(&records);
    let first = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(7)])
        .unwrap();
    let second = heap
        .heap
        .allocate(heap.named_layout(1).unwrap(), &[RecordValue::Int(8)])
        .unwrap();
    let scalar = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    heap.commit_typed(ValueType::RecordRef(0), first.encoded() as i64)
        .unwrap();
    for ty in [
        ValueType::RecordRef(1),
        ValueType::ListRef(0),
        ValueType::StringRef,
        ValueType::RecordRef(32),
    ] {
        assert!(heap.commit_typed(ty, first.encoded() as i64).is_err());
        assert_eq!(heap.committed_ref(), Some(first));
    }
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    for arguments in [
        [2, second.encoded() as i64, 0],
        [2, scalar.encoded() as i64, 0],
        [3, 2, 0],
        [32, 0, 0],
    ] {
        let before = heap.stats();
        rebind_heap(&mut context, &mut heap);
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with live `flag` and null roots.
            unsafe { bytes(&mut context, wings_abi::HEAP_RECORD_NEW, arguments) },
            (STATUS_INVALID_ROOT, 79)
        );
        assert_eq!(heap.stats(), before);
    }
    rebind_heap(&mut context, &mut heap);
    for arguments in [
        [1, first.encoded() as i64, 0],
        [0, second.encoded() as i64, 0],
        [0, first.encoded() as i64, 1],
    ] {
        assert_eq!(
            // SAFETY: `context` is freshly bound to `heap` with live `flag` and null roots.
            unsafe { bytes(&mut context, wings_abi::HEAP_RECORD_FIELD, arguments) },
            (STATUS_INVALID_ROOT, 79)
        );
    }
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert!(
        heap.typed_reference(ValueType::RecordRef(1), second.encoded() as i64)
            .is_err()
    );
    assert_eq!(heap.committed_ref(), Some(first));
    rebind_heap(&mut context, &mut heap);
    // SAFETY: `context` is freshly bound to `heap` with live `flag` and null roots.
    let (status, holder) = unsafe {
        bytes(
            &mut context,
            wings_abi::HEAP_RECORD_NEW,
            [2, first.encoded() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    heap.commit_typed(ValueType::RecordRef(2), holder as i64)
        .unwrap();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.heap.get(first, 0).unwrap(), RecordValue::Int(7));
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn named_layout_capacity_and_failed_initialization_preserve_accounting() {
    use wings_abi::{RecordSchema, ValueType};
    let records: Vec<_> = (0..32)
        .map(|index| RecordSchema {
            name: format!("Record{index}"),
            fields: (0..8)
                .map(|field| (format!("field{field}"), ValueType::Int))
                .collect(),
        })
        .collect();
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let baseline = runtime.used();
    let heap = AotHeap::new_with_records(&account, 1, &records).unwrap();
    let charge = account.used().bytes;
    assert_eq!(heap.named_layouts().len(), 32);
    assert_ne!(
        heap.named_layout(0).unwrap(),
        heap.named_layout(31).unwrap()
    );
    drop(heap);
    assert_eq!(runtime.used(), baseline);
    let filler = account
        .reserve(Resources {
            bytes: limits.bytes - charge + 1,
            ..Resources::default()
        })
        .unwrap();
    let filled = runtime.used();
    assert!(AotHeap::new_with_records(&account, 1, &records).is_err());
    assert_eq!(runtime.used(), filled);
    drop(filler);
    let mut invalid = records.clone();
    invalid[0].fields[0].1 = ValueType::RecordRef(0);
    assert!(AotHeap::new_with_records(&account, 1, &invalid).is_err());
    assert_eq!(runtime.used(), baseline);
    drop((account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
