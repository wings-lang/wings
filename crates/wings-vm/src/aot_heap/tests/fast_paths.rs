use super::*;
use std::sync::atomic::AtomicU32;
use wings_abi::{HEAP_CONCAT_BYTES, HEAP_MAP_CONTAINS, HEAP_MAP_EMPTY, HEAP_MAP_GET, HEAP_MAP_SET};

#[test]
fn empty_concat_shares_large_backing_in_both_orders() {
    let (vm, mut heap) = fixture(8);
    heap.heap.grow().unwrap();
    let source = raw_bytes(&mut heap, &[17; 2048]);
    let empty = raw_bytes(&mut heap, &[]);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;
    let original = heap.heap.import_reference(source).unwrap();
    let backing = heap.heap.bytes(original).unwrap().as_ptr();
    for (left, right) in [(source, empty), (empty, source)] {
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
    assert_eq!(vm.used(), Resources::default());
}

#[test]
fn scalar_map_reads_respect_versions_and_distinguish_missing_from_zero() {
    let (vm, mut heap) = fixture(8);
    heap.heap.grow().unwrap();
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;
    let mut empty = 0;
    assert_eq!(
        unsafe { heap_call(&mut context, HEAP_MAP_EMPTY, 0, &mut empty) },
        STATUS_OK
    );
    let mut call = |operation, map: u64, value| unsafe {
        bytes(&mut context, operation, [map as i64, -7, value])
    };
    let (status, first) = call(HEAP_MAP_SET, empty, 0);
    assert_eq!(status, STATUS_OK);
    let (status, second) = call(HEAP_MAP_SET, first, 42);
    assert_eq!(status, STATUS_OK);
    assert_eq!(call(HEAP_MAP_CONTAINS, empty, 0), (STATUS_OK, 0));
    assert_eq!(call(HEAP_MAP_GET, empty, 0).0, STATUS_INVALID_ROOT);
    assert_eq!(call(HEAP_MAP_CONTAINS, first, 0), (STATUS_OK, 1));
    assert_eq!(call(HEAP_MAP_GET, first, 0), (STATUS_OK, 0));
    assert_eq!(call(HEAP_MAP_GET, second, 0), (STATUS_OK, 42));
    drop(heap);
    assert_eq!(vm.used(), Resources::default());
}
