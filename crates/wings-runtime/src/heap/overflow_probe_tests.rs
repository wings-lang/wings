use super::*;

fn make_heap(max_capacity: usize) -> (ResourceAccount, ResourceAccount, RecordHeap) {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();
    let heap = RecordHeap::new(&process, max_capacity, 4).unwrap();
    (runtime, process, heap)
}

#[test]
fn overflow_width_distribution_probe() {
    // Scenario 1: Single 3-4 field $State (Small single slab, 0 waste).
    let (runtime, _proc, mut heap) = make_heap(64);
    let state4 = heap.register_layout(&[FieldType::Int; 4]).unwrap();
    let s0 = heap.allocate(state4, &[RecordValue::Int(1); 4]).unwrap();
    let snap_single_small = heap.overflow_snapshot();
    assert_eq!(snap_single_small.actual_entry_bytes, 16);
    assert_eq!(snap_single_small.live_entries, 1);
    assert_eq!(snap_single_small.live_width_waste_bytes, 0);
    assert_eq!(snap_single_small.free_entry_bytes, 0);

    // Scenario 2: $State (4 fields) + 1 temp record/closure (3 fields) -> promotes to Full pool (48 B/entry).
    let closure3 = heap.register_layout(&[FieldType::Int; 3]).unwrap();
    let c0 = heap.allocate(closure3, &[RecordValue::Int(2); 3]).unwrap();
    let snap_two_small = heap.overflow_snapshot();
    assert_eq!(snap_two_small.actual_entry_bytes, 48);
    assert_eq!(snap_two_small.capacity, 2);
    assert_eq!(snap_two_small.live_entries, 2);
    assert_eq!(snap_two_small.live_small_needed, 2);
    assert_eq!(snap_two_small.live_width_waste_bytes, 64); // 2 * (48 - 16)
    assert_eq!(snap_two_small.free_entry_bytes, 0);

    // Scenario 3: Burst of 8 small records/closures (3-4 fields) alongside $State -> capacity 16 in Full pool.
    let mut roots = ShadowRoots::new(&heap, 32).unwrap();
    let mut frame = roots.frame();
    frame.push(&heap, s0).unwrap();
    frame.push(&heap, c0).unwrap();
    let mut temps = Vec::new();
    for i in 0..8i64 {
        let r = heap.allocate(closure3, &[RecordValue::Int(i); 3]).unwrap();
        frame.push(&heap, r).unwrap();
        temps.push(r);
    }
    let snap_burst_small = heap.overflow_snapshot();
    assert_eq!(snap_burst_small.actual_entry_bytes, 48);
    assert_eq!(snap_burst_small.live_entries, 10);
    assert_eq!(snap_burst_small.capacity, 16);
    assert_eq!(snap_burst_small.live_width_waste_bytes, 10 * 32);
    assert_eq!(snap_burst_small.free_entry_bytes, 6 * 48);

    // Scenario 4: Mixed width (one 12-field wide record forces entire 16-slot pool to Large 112 B/entry).
    let wide12 = heap.register_layout(&[FieldType::Int; 12]).unwrap();
    let w0 = heap.allocate(wide12, &[RecordValue::Int(9); 12]).unwrap();
    frame.push(&heap, w0).unwrap();
    let snap_mixed = heap.overflow_snapshot();
    assert_eq!(snap_mixed.actual_entry_bytes, 112);
    assert_eq!(snap_mixed.live_entries, 11);
    assert_eq!(snap_mixed.live_small_needed, 10);
    assert_eq!(snap_mixed.live_large_needed, 1);
    assert_eq!(snap_mixed.live_width_waste_bytes, 10 * (112 - 16));
    assert_eq!(snap_mixed.free_entry_bytes, 5 * 112);

    // Scenario 5: Post-GC active retention (only $State s0 remains alive, max_spare = 1 -> stays in pool with 2 slots).
    drop(frame);
    roots.replace(&[Some(s0)]);
    heap.collect(&roots).unwrap();
    let snap_post_gc = heap.overflow_snapshot();
    assert_eq!(snap_post_gc.live_entries, 1);
    assert_eq!(snap_post_gc.capacity, 2);
    assert_eq!(snap_post_gc.actual_entry_bytes, 112);
    assert_eq!(snap_post_gc.live_width_waste_bytes, 112 - 16);
    assert_eq!(snap_post_gc.free_entry_bytes, 112);

    // Scenario 6: Idle drain (drop_spare_buffer -> demotes back to OneSmall 16 B, 0 waste).
    heap.drop_spare_buffer();
    let snap_drained = heap.overflow_snapshot();
    assert_eq!(snap_drained.actual_entry_bytes, 16);
    assert_eq!(snap_drained.capacity, 1);
    assert_eq!(snap_drained.live_entries, 1);
    assert_eq!(snap_drained.live_width_waste_bytes, 0);
    assert_eq!(snap_drained.free_entry_bytes, 0);

    eprintln!("single_small: {snap_single_small:?}");
    eprintln!("two_small:    {snap_two_small:?}");
    eprintln!("burst_small:  {snap_burst_small:?}");
    eprintln!("mixed_large:  {snap_mixed:?}");
    eprintln!("post_gc:      {snap_post_gc:?}");
    eprintln!("post_drain:   {snap_drained:?}");

    drop((roots, heap));
    assert_eq!(runtime.used(), Resources::default());
}

#[cfg(feature = "transfer-probe")]
#[test]
fn overflow_event_counters_record_grow_upgrade_and_compact() {
    let (runtime, _proc, mut heap) = make_heap(64);
    let state4 = heap.register_layout(&[FieldType::Int; 4]).unwrap();
    let wide12 = heap.register_layout(&[FieldType::Int; 12]).unwrap();
    let before = overflow_probe_stats();

    let s0 = heap.allocate(state4, &[RecordValue::Int(1); 4]).unwrap();
    let s1 = heap.allocate(state4, &[RecordValue::Int(2); 4]).unwrap();
    let s2 = heap.allocate(state4, &[RecordValue::Int(3); 4]).unwrap();
    let w0 = heap.allocate(wide12, &[RecordValue::Int(9); 12]).unwrap();

    let mut roots = ShadowRoots::new(&heap, 8).unwrap();
    roots.replace(&[Some(s0)]);
    heap.collect(&roots).unwrap();
    heap.drop_spare_buffer();

    let after = overflow_probe_stats();
    let grow = after.grow_count - before.grow_count;
    let grow_bytes = after.grow_copy_bytes - before.grow_copy_bytes;
    let upgrade = after.upgrade_count - before.upgrade_count;
    let upgrade_bytes = after.upgrade_copy_bytes - before.upgrade_copy_bytes;
    let compact = after.compact_count - before.compact_count;
    let compact_bytes = after.compact_copy_bytes - before.compact_copy_bytes;
    assert!(grow >= 1 && grow_bytes >= 96);
    assert!(upgrade >= 2 && upgrade_bytes >= 16 + 192);
    assert!(compact >= 2 && compact_bytes >= 112 + 16);
    eprintln!(
        "overflow_events: grow={grow}({grow_bytes}B) upgrade={upgrade}({upgrade_bytes}B) compact={compact}({compact_bytes}B)"
    );
    let _ = (s1, s2, w0);
    drop((roots, heap));
    assert_eq!(runtime.used(), Resources::default());
}
