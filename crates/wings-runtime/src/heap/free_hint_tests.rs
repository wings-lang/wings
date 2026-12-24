use super::map::{self, MapEntry};
use super::*;

fn process_account(limits: Resources) -> (ResourceAccount, ResourceAccount) {
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    (runtime, account)
}

#[test]
fn slow_record_allocation_advances_stale_free_hint() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 8, 2).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let first = heap.allocate(layout, &[RecordValue::Int(1)]).unwrap();
    assert_eq!(first.slot, 0);
    // A compacted or restored heap can leave the hint on an occupied slot.
    heap.free_hint = 0;
    let second = heap.allocate(layout, &[RecordValue::Int(2)]).unwrap();
    assert_eq!(second.slot, 1);
    assert_eq!(heap.free_hint, 2);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slow_map_allocation_advances_stale_free_hint() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 8, 2).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let occupied = heap.allocate(layout, &[RecordValue::Int(0)]).unwrap();
    assert_eq!(occupied.slot, 0);
    heap.free_hint = 0;
    let mut equal = |left: u64, right: u64| Ok(left == right);
    let base = StoredMap::empty(0);
    let entry = MapEntry {
        hash: map::hash_scalar_key(7),
        key: 7,
        value: 70,
    };
    let prepared = PreparedMap::from_insert(&base, entry, &account, &mut equal).unwrap();
    let mut pending = Some(prepared);
    let mut cursor = 0;
    let reference = heap
        .allocate_map_chunk(&mut pending, &mut cursor)
        .unwrap()
        .unwrap();
    assert_eq!(reference.slot, 1);
    assert_eq!(heap.free_hint, 2);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slow_buffer_allocation_advances_stale_free_hint() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 8, 2).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let occupied = heap.allocate(layout, &[RecordValue::Int(0)]).unwrap();
    assert_eq!(occupied.slot, 0);
    heap.free_hint = 0;
    let mut buffer = heap.prepare_bytes(8).unwrap();
    buffer.as_mut_vec().resize(8, 0);
    let mut buffer = Some(buffer);
    let mut cursor = 0;
    let reference = heap
        .allocate_bytes_chunk(&mut buffer, &mut cursor)
        .unwrap()
        .unwrap();
    assert_eq!(reference.slot, 1);
    assert_eq!(heap.free_hint, 2);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
