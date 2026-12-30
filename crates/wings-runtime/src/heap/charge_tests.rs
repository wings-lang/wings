use super::*;

fn assert_breakdown_matches(heap: &RecordHeap) -> HeapChargeBreakdown {
    let stats = heap.stats();
    let breakdown = heap.charge_breakdown();
    assert_eq!(breakdown.total_bytes(), stats.charged_bytes);
    breakdown
}

fn process_account(limits: Resources) -> (ResourceAccount, ResourceAccount) {
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    (runtime, account)
}

fn alloc_bytes(heap: &mut RecordHeap, len: usize, fill: u8) -> HeapRef {
    let mut buf = heap.prepare_bytes(len).unwrap();
    buf.as_mut_vec().resize(len, fill);
    let mut pending = Some(buf);
    let mut cursor = 0;
    loop {
        if let Some(reference) = heap
            .allocate_bytes_chunk(&mut pending, &mut cursor)
            .unwrap()
        {
            return reference;
        }
    }
}

#[test]
fn charge_breakdown_matches_stats_for_empty_grow_and_shrink() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new_elastic(&account, 8, 64, 4).unwrap();
    let empty = assert_breakdown_matches(&heap);
    assert_eq!(empty.table_charged_bytes, heap.stats().charged_bytes);
    assert!(empty.table_charged_bytes > 0);
    assert_eq!(empty.overflow_charged_bytes, 0);
    assert_eq!(empty.buffer_charged_bytes, 0);
    assert_eq!(empty.map_charged_bytes, 0);
    assert_eq!(empty.spare_buffer_charged_bytes, 0);

    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let mut handles = Vec::new();
    for value in 0..20i64 {
        handles.push(heap.allocate(layout, &[RecordValue::Int(value)]).unwrap());
    }
    let grown = assert_breakdown_matches(&heap);
    assert!(grown.table_charged_bytes > empty.table_charged_bytes);
    assert_eq!(grown.overflow_charged_bytes, 0);
    assert_eq!(grown.total_bytes(), grown.table_charged_bytes);

    let mut roots = ShadowRoots::new(&heap, 2).unwrap();
    roots.replace(&[Some(handles[0]), Some(handles[1])]);
    heap.collect(&roots).unwrap();
    assert!(heap.try_shrink().unwrap());
    assert!(heap.try_shrink().unwrap());
    let shrunk = assert_breakdown_matches(&heap);
    assert!(shrunk.table_charged_bytes < grown.table_charged_bytes);
    assert_eq!(shrunk.total_bytes(), shrunk.table_charged_bytes);

    drop((heap, roots));
    assert_eq!(account.used(), Resources::default());
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn charge_breakdown_separates_live_buffers_from_spare_pool() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 16, 4).unwrap();
    let base = assert_breakdown_matches(&heap);

    let len = 4096usize;
    let _temp = alloc_bytes(&mut heap, len, 1);
    let live = alloc_bytes(&mut heap, len, 2);
    let both_live = assert_breakdown_matches(&heap);
    assert_eq!(both_live.buffer_charged_bytes, 2 * len as u64);
    assert_eq!(both_live.spare_buffer_charged_bytes, 0);
    assert_eq!(both_live.table_charged_bytes, base.table_charged_bytes);

    heap.sweep_except_sole_leaf(live);
    let swept = assert_breakdown_matches(&heap);
    assert_eq!(swept.buffer_charged_bytes, len as u64);
    assert_eq!(swept.spare_buffer_charged_bytes, len as u64);

    heap.drop_spare_buffer();
    let dropped = assert_breakdown_matches(&heap);
    assert_eq!(dropped.buffer_charged_bytes, len as u64);
    assert_eq!(dropped.spare_buffer_charged_bytes, 0);

    let mut roots = ShadowRoots::new(&heap, 1).unwrap();
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    let empty = assert_breakdown_matches(&heap);
    assert_eq!(empty.buffer_charged_bytes, 0);
    assert_eq!(empty.spare_buffer_charged_bytes, 0);
    assert_eq!(empty.total_bytes(), base.total_bytes());

    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn table_breakdown_reconciles_budget_and_materialized_storage() {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let (runtime, account) = process_account(limits);

    // Small heap (capacity <= 64): bitmaps are inline, worklist is unmaterialized.
    let mut small = RecordHeap::new_elastic(&account, 8, 128, 4).unwrap();
    let charge_small = assert_breakdown_matches(&small);
    let tbl_small = small.table_breakdown();
    assert_eq!(tbl_small.slot_capacity, 8);
    assert_eq!(tbl_small.slot_table_bytes, 8 * 32);
    assert_eq!(tbl_small.bitmap_materialized_bytes, 0);
    assert_eq!(tbl_small.worklist_materialized_bytes, 0);
    assert_eq!(
        tbl_small.total_budget_bytes(),
        charge_small.table_charged_bytes
    );

    // Grow past 64 slots to 128: bitmaps move to heap, worklist stays lazy until GC with roots.
    let layout = small.register_layout(&[FieldType::Int]).unwrap();
    let mut handles = Vec::new();
    for i in 0..70i64 {
        handles.push(small.allocate(layout, &[RecordValue::Int(i)]).unwrap());
    }
    let charge_grown = assert_breakdown_matches(&small);
    let tbl_before_gc = small.table_breakdown();
    assert_eq!(tbl_before_gc.slot_capacity, 128);
    assert_eq!(tbl_before_gc.slot_table_bytes, 128 * 32);
    assert_eq!(tbl_before_gc.bitmap_materialized_bytes, 2 * 2 * 8);
    assert_eq!(tbl_before_gc.worklist_materialized_bytes, 0);
    assert_eq!(
        tbl_before_gc.total_budget_bytes(),
        charge_grown.table_charged_bytes
    );

    // Full GC with live roots materializes the lazy worklist; dropping worklist clears it.
    let mut roots = ShadowRoots::new(&small, 4).unwrap();
    roots.replace(&[Some(handles[0])]);
    small.collect(&roots).unwrap();
    let tbl_after_gc = small.table_breakdown();
    assert_eq!(tbl_after_gc.worklist_materialized_bytes, 128 * 4);
    assert_eq!(
        tbl_after_gc.total_budget_bytes(),
        small.charge_breakdown().table_charged_bytes
    );
    small.drop_worklist();
    assert_eq!(small.table_breakdown().worklist_materialized_bytes, 0);

    drop((roots, small));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn table_budget_covers_both_bitmaps_across_63_64_65_slots_and_grow_shrink_cycles() {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let (runtime, account) = process_account(limits);

    // Direct check across the inline-to-external bitmap boundary (63, 64, 65 slots),
    // asserting against independent allocation math rather than reusing table_bytes.
    for cap in [63usize, 64, 65] {
        let mut heap = RecordHeap::new(&account, cap, 2).unwrap();
        let layout = heap.register_layout(&[FieldType::Int]).unwrap();
        let r = heap
            .allocate(layout, &[RecordValue::Int(cap as i64)])
            .unwrap();
        let expected_bitmap_bytes = if cap <= 64 {
            0u64
        } else {
            (2 * cap.div_ceil(64) * 8) as u64
        };
        let expected_slot_bytes = (cap * std::mem::size_of::<Slot>()) as u64;
        let expected_schema_bytes = (2 * std::mem::size_of::<Schema>()) as u64;
        let expected_worklist_bytes = (cap * std::mem::size_of::<u32>()) as u64;

        let before = heap.table_breakdown();
        assert_eq!(before.bitmap_materialized_bytes, expected_bitmap_bytes);
        assert!(before.bitmap_budget_bytes >= expected_bitmap_bytes);
        assert!(
            heap.charge_breakdown().table_charged_bytes
                >= before.struct_bytes
                    + expected_slot_bytes
                    + expected_bitmap_bytes
                    + expected_schema_bytes
        );

        // Trigger GC with a live root to materialize the lazy worklist when cap > 64.
        let mut roots = ShadowRoots::new(&heap, 2).unwrap();
        roots.replace(&[Some(r)]);
        heap.collect(&roots).unwrap();
        let after = heap.table_breakdown();
        let expected_actual_worklist = if cap > 64 { expected_worklist_bytes } else { 0 };
        assert_eq!(after.worklist_materialized_bytes, expected_actual_worklist);
        assert!(
            heap.charge_breakdown().table_charged_bytes
                >= after.struct_bytes
                    + expected_slot_bytes
                    + expected_bitmap_bytes
                    + expected_actual_worklist
                    + expected_schema_bytes
        );
        drop((roots, heap));
        assert_eq!(runtime.used(), Resources::default());
    }

    // Repeated grow/shrink cycles crossing the 64-slot threshold.
    let mut elastic = RecordHeap::new_elastic(&account, 8, 256, 2).unwrap();
    let layout = elastic.register_layout(&[FieldType::Int]).unwrap();
    let mut roots = ShadowRoots::new(&elastic, 2).unwrap();
    for _ in 0..3 {
        let mut last = None;
        for i in 0..70i64 {
            last = Some(elastic.allocate(layout, &[RecordValue::Int(i)]).unwrap());
        }
        assert!(elastic.stats().capacity > 64);
        roots.replace(&[last]);
        elastic.collect(&roots).unwrap();
        let grown = elastic.table_breakdown();
        assert!(grown.bitmap_budget_bytes >= grown.bitmap_materialized_bytes);
        assert!(
            elastic.charge_breakdown().table_charged_bytes
                >= grown.struct_bytes + grown.total_materialized_heap_bytes()
        );
        assert_breakdown_matches(&elastic);

        roots.replace(&[]);
        elastic.collect(&roots).unwrap();
        elastic.shrink_idle().unwrap();
        let shrunk = elastic.table_breakdown();
        assert!(shrunk.slot_capacity <= 64);
        assert_eq!(shrunk.bitmap_materialized_bytes, 0);
        assert_eq!(shrunk.bitmap_budget_bytes, 0);
        assert_breakdown_matches(&elastic);
    }

    drop((roots, elastic));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn charge_breakdown_tracks_overflow_pool_and_refunds() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 32, 4).unwrap();
    let wide = heap.register_layout(&[FieldType::Int; 6]).unwrap();
    let before = assert_breakdown_matches(&heap);
    assert_eq!(before.overflow_charged_bytes, 0);

    let mut handles = Vec::new();
    for value in 0..6i64 {
        handles.push(heap.allocate(wide, &[RecordValue::Int(value); 6]).unwrap());
    }
    let with_overflow = assert_breakdown_matches(&heap);
    assert!(with_overflow.overflow_charged_bytes > 0);
    assert_eq!(
        with_overflow.table_charged_bytes,
        before.table_charged_bytes
    );

    let mut roots = ShadowRoots::new(&heap, 2).unwrap();
    roots.replace(&[Some(handles[0]), Some(handles[1])]);
    heap.collect(&roots).unwrap();
    let retained = assert_breakdown_matches(&heap);
    assert!(retained.overflow_charged_bytes > 0);
    assert!(retained.overflow_charged_bytes < with_overflow.overflow_charged_bytes);

    heap.drop_spare_buffer();
    let compact = assert_breakdown_matches(&heap);
    assert!(compact.overflow_charged_bytes <= retained.overflow_charged_bytes);

    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    let empty = assert_breakdown_matches(&heap);
    assert_eq!(empty.overflow_charged_bytes, 0);
    assert_eq!(empty.total_bytes(), empty.table_charged_bytes);

    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn charge_breakdown_counts_shared_map_nodes_once_across_versions() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 64, 2).unwrap();
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    let mut equal = |left: u64, right: u64| Ok(left == right);

    let empty = StoredMap::empty(0);
    let mut current: Option<HeapRef> = None;
    for key in 0..12u64 {
        let entry = map::MapEntry {
            hash: map::hash_scalar_key(key),
            key,
            value: key + 1,
        };
        let next = {
            let base = current
                .map(|reference| heap.map(reference).unwrap())
                .unwrap_or(&empty);
            PreparedMap::from_insert(base, entry, &account, &mut equal).unwrap()
        };
        let mut pending = Some(next);
        let mut cursor = 0;
        current = Some(loop {
            if let Some(reference) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
                break reference;
            }
        });
    }
    let v1 = current.unwrap();
    let next = {
        let base = heap.map(v1).unwrap();
        let entry = map::MapEntry {
            hash: map::hash_scalar_key(12),
            key: 12,
            value: 13,
        };
        PreparedMap::from_insert(base, entry, &account, &mut equal).unwrap()
    };
    let mut pending = Some(next);
    let mut cursor = 0;
    let v2 = loop {
        if let Some(reference) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
            break reference;
        }
    };

    roots.replace(&[Some(v1), Some(v2)]);
    heap.collect(&roots).unwrap();
    let both = assert_breakdown_matches(&heap);
    assert!(both.map_charged_bytes > 0);
    assert_eq!(both.buffer_charged_bytes, 0);
    assert_eq!(both.spare_buffer_charged_bytes, 0);

    roots.replace(&[Some(v2)]);
    heap.collect(&roots).unwrap();
    let latest = assert_breakdown_matches(&heap);
    assert!(latest.map_charged_bytes > 0);
    assert!(latest.map_charged_bytes < both.map_charged_bytes);
    assert_eq!(latest.table_charged_bytes, both.table_charged_bytes);

    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    let empty = assert_breakdown_matches(&heap);
    assert_eq!(empty.map_charged_bytes, 0);
    assert_eq!(empty.total_bytes(), empty.table_charged_bytes);

    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn charge_breakdown_stays_consistent_across_minor_and_full_collections() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 64, 4).unwrap();
    let scalar = heap.register_layout(&[FieldType::Int]).unwrap();
    let linked = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();
    let mut head = heap.allocate(scalar, &[RecordValue::Int(0)]).unwrap();
    for value in 1..16i64 {
        head = heap
            .allocate(linked, &[RecordValue::Int(value), RecordValue::Ref(head)])
            .unwrap();
    }
    let mut roots = ShadowRoots::new(&heap, 1).unwrap();
    roots.replace(&[Some(head)]);

    let before = assert_breakdown_matches(&heap);
    heap.collect_minor(&roots).unwrap();
    let after_minor = assert_breakdown_matches(&heap);
    assert!(after_minor.total_bytes() <= before.total_bytes());
    assert_eq!(after_minor.table_charged_bytes, before.table_charged_bytes);

    heap.collect(&roots).unwrap();
    let after_full = assert_breakdown_matches(&heap);
    assert!(after_full.total_bytes() <= after_minor.total_bytes());
    assert_eq!(after_full.total_bytes(), heap.stats().charged_bytes);

    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn charge_breakdown_unchanged_when_growth_quota_rejects() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let account_baseline = account.used();
    let mut heap = RecordHeap::new_elastic(&account, 2, 4, 2).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    heap.allocate(layout, &[RecordValue::Int(1)]).unwrap();
    heap.allocate(layout, &[RecordValue::Int(2)]).unwrap();
    let before = assert_breakdown_matches(&heap);
    let used = account.used();

    let held = runtime
        .reserve_bytes(limits.bytes - used.bytes - 1)
        .unwrap();
    assert!(heap.allocate(layout, &[RecordValue::Int(3)]).is_err());
    assert_eq!(account.used(), used);
    assert_eq!(assert_breakdown_matches(&heap), before);
    drop(held);

    heap.allocate(layout, &[RecordValue::Int(3)]).unwrap();
    let grown = assert_breakdown_matches(&heap);
    assert!(grown.table_charged_bytes > before.table_charged_bytes);
    assert_eq!(grown.total_bytes(), heap.stats().charged_bytes);

    drop(heap);
    assert_eq!(account.used(), account_baseline);
    assert_eq!(runtime.used(), Resources::default());
}
