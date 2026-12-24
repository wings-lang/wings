use super::slot_probe::{SlotProbeGuard, record_inplace_reuses, slot_probe_layout_label};
use super::*;

#[test]
fn slot_probe_records_inline_and_slow_new_slots() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = RecordHeap::new(&account, 8, 2).unwrap();
    let probe = SlotProbeGuard::new();
    let before = probe.stats();

    // Simulate one generated inline allocation at heap_free_hint.
    let hint = u32::from(heap.free_hint);
    let index = hint as usize;
    let capacity = heap.slots.len();
    heap.free_bits.as_mut_slice(capacity)[index >> 6] &= !(1u64 << (index & 63));
    heap.slots[index].layout = wings_abi::HEAP_LAYOUT_CONS_LIST;
    heap.slots[index].occupied = true;
    heap.slots[index].unique = 1;
    heap.commit_inline_allocs(hint + 1, 1);

    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let allocated = heap.allocate(layout, &[RecordValue::Int(7)]).unwrap();
    assert_eq!(allocated.slot as usize, 1);

    let after = probe.stats();
    assert_eq!(after.inline_new_slots - before.inline_new_slots, 1);
    assert_eq!(after.slow_new_slots - before.slow_new_slots, 1);
    assert_eq!(
        after.new_slots_by_layout[wings_abi::HEAP_LAYOUT_CONS_LIST as usize]
            - before.new_slots_by_layout[wings_abi::HEAP_LAYOUT_CONS_LIST as usize],
        1
    );
    let total_new: u64 = after
        .new_slots_by_layout
        .iter()
        .zip(before.new_slots_by_layout.iter())
        .map(|(after, before)| after - before)
        .sum();
    assert_eq!(total_new, 2);
    assert_eq!(slot_probe_layout_label(1, &[]), "cons_list");
    assert_eq!(
        slot_probe_layout_label(
            usize::from(wings_abi::HEAP_LAYOUT_NAMED_BASE),
            &[wings_abi::RecordSchema {
                name: "$State".into(),
                fields: Vec::new(),
            }],
        ),
        "$State"
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slot_probe_records_collections_and_inplace_reuse() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = RecordHeap::new(&account, 8, 2).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let live = heap.allocate(layout, &[RecordValue::Int(1)]).unwrap();
    let _garbage = heap.allocate(layout, &[RecordValue::Int(2)]).unwrap();
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    let mut frame = roots.frame();
    frame.push(&heap, live).unwrap();
    let probe = SlotProbeGuard::new();
    let before = probe.stats();
    let stats = frame.collect(&mut heap).unwrap();
    let after = probe.stats();
    assert_eq!(after.gc_full_count - before.gc_full_count, 1);
    assert_eq!(after.gc_minor_count - before.gc_minor_count, 0);
    assert_eq!(
        after.gc_live_before_slots - before.gc_live_before_slots,
        stats.before as u64
    );
    assert_eq!(
        after.gc_live_after_slots - before.gc_live_after_slots,
        stats.retained as u64
    );
    assert_eq!(
        after.gc_reclaimed_slots - before.gc_reclaimed_slots,
        stats.reclaimed as u64
    );
    let reuse_before = probe.stats().inplace_reuse_slots;
    record_inplace_reuses(3);
    assert_eq!(probe.stats().inplace_reuse_slots - reuse_before, 3);
    drop(frame);
    drop(roots);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slot_probe_guards_isolate_parallel_threads() {
    let handles: Vec<_> = (1..=8u64)
        .map(|count| {
            std::thread::spawn(move || {
                let probe = SlotProbeGuard::new();
                for _ in 0..count {
                    record_inplace_reuses(1);
                }
                assert_eq!(probe.stats().inplace_reuse_slots, count);
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
}

#[test]
fn slot_probe_records_int_slice_tail_view() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = RecordHeap::new(&account, 8, 2).unwrap();
    let probe = SlotProbeGuard::new();
    let shared = crate::heap::encode_int_slice(&[1, 2, 3, 4]);
    let mut buffer = Some(heap.prepare_shared_bytes(shared).unwrap());
    let mut cursor = 0;
    let SlotAlloc::Done(source) = heap
        .allocate_int_slice_chunk_opt(&mut buffer, 0, 4, &mut cursor, true)
        .unwrap()
    else {
        panic!("expected int slice root allocation");
    };
    let before = probe.stats();
    let SlotAlloc::Done(tail) = heap
        .allocate_int_slice_tail_chunk(source, 1, 3, &mut cursor, true)
        .unwrap()
    else {
        panic!("expected int slice tail allocation");
    };
    let after = probe.stats();
    assert_eq!(after.slow_new_slots - before.slow_new_slots, 1);
    assert_eq!(after.inline_new_slots, before.inline_new_slots);
    let changed: Vec<(usize, u64)> = after
        .new_slots_by_layout
        .iter()
        .zip(before.new_slots_by_layout.iter())
        .enumerate()
        .filter_map(|(bucket, (after, before))| {
            let delta = after - before;
            (delta != 0).then_some((bucket, delta))
        })
        .collect();
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].1, 1);
    assert_eq!(slot_probe_layout_label(changed[0].0, &[]), "int_slice");
    assert_eq!(
        heap.int_slice_view(tail)
            .unwrap()
            .map(|(_, start, len)| (start, len)),
        Some((1, 3))
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
