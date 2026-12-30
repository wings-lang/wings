use super::map::{
    FNV_OFFSET, MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry, fnv1a_finish, fnv1a_update,
};
use super::*;

fn make_accounts(
    runtime_bytes: u64,
    tenant_bytes: u64,
    process_bytes: u64,
) -> (ResourceAccount, ResourceAccount, ResourceAccount) {
    let make_limits = |bytes| Resources {
        bytes,
        processes: 8,
        messages: 64,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(make_limits(runtime_bytes));
    let tenant = runtime.tenant(make_limits(tenant_bytes)).unwrap();
    let process = tenant.process(make_limits(process_bytes)).unwrap();
    (runtime, tenant, process)
}

fn alloc_string(heap: &mut RecordHeap, text: &str) -> HeapRef {
    let mut buf = heap.prepare_bytes(text.len()).unwrap();
    buf.as_mut_vec().extend_from_slice(text.as_bytes());
    let mut pending = Some(buf);
    let mut cursor = 0;
    loop {
        if let Some(r) = heap
            .allocate_string_chunk(&mut pending, text.chars().count(), &mut cursor)
            .unwrap()
        {
            return r;
        }
    }
}

fn hash_str(text: &str) -> u64 {
    fnv1a_finish(fnv1a_update(FNV_OFFSET, text.as_bytes()))
}

fn insert_str_ref_map(
    heap: &mut RecordHeap,
    account: &ResourceAccount,
    current: Option<HeapRef>,
    key_ref: HeapRef,
    key_text: &str,
    val_ref: HeapRef,
) -> HeapRef {
    let hash = hash_str(key_text);
    let prepared = {
        let empty = StoredMap::empty(MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF);
        let base = current.map(|r| heap.map(r).unwrap()).unwrap_or(&empty);
        let mut eq = |a: u64, b: u64| -> Result<bool, u32> {
            let a_ref = heap.import_reference(a).map_err(|_| 1u32)?;
            let b_ref = heap.import_reference(b).map_err(|_| 1u32)?;
            Ok(heap.string_view(a_ref).map_err(|_| 1u32)?.0
                == heap.string_view(b_ref).map_err(|_| 1u32)?.0)
        };
        PreparedMap::from_insert(
            base,
            MapEntry {
                hash,
                key: key_ref.encoded(),
                value: val_ref.encoded(),
            },
            account,
            &mut eq,
        )
        .unwrap()
    };
    let mut pending = Some(prepared);
    let mut cursor = 0;
    loop {
        if let Some(r) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
            return r;
        }
    }
}

fn lookup_str_ref_map(heap: &RecordHeap, map_ref: HeapRef, key_text: &str) -> Option<HeapRef> {
    let hash = hash_str(key_text);
    let stored = heap.map(map_ref).unwrap();
    let mut eq = |existing: u64, _probe: u64| -> Result<bool, u32> {
        let existing_ref = heap.import_reference(existing).map_err(|_| 1u32)?;
        Ok(heap.string_view(existing_ref).map_err(|_| 1u32)?.0 == key_text.as_bytes())
    };
    let encoded = stored.lookup(hash, 0, &mut eq).unwrap()?;
    Some(heap.import_reference(encoded).unwrap())
}

#[test]
fn elastic_heap_grows_from_two_to_max_records_and_rejects_overflow() {
    // Coroutine-stack safety: `Collection` stays compact even with 65,536 max slots.
    assert!(
        std::mem::size_of::<Collection>() <= 640,
        "Collection grew to {} bytes",
        std::mem::size_of::<Collection>()
    );

    let (runtime, _tenant, process) = make_accounts(64 << 20, 64 << 20, 64 << 20);
    // Above MAX_RECORDS is rejected before any charge is taken.
    assert!(RecordHeap::new(&process, MAX_RECORDS + 1, 4).is_err());
    assert!(RecordHeap::new_elastic(&process, 2, MAX_RECORDS + 1, 4).is_err());
    assert_eq!(runtime.used(), Resources::default());

    let mut heap = RecordHeap::new_elastic(&process, 2, MAX_RECORDS, 4).unwrap();
    assert_eq!(heap.stats().capacity, 2);
    let link = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();

    // Grow across every power of two up to exact MAX_RECORDS (65,536).
    let mut head = heap.allocate(leaf, &[RecordValue::Int(0)]).unwrap();
    let mut seen_caps = vec![heap.stats().capacity];
    for i in 1..MAX_RECORDS {
        head = heap
            .allocate(link, &[RecordValue::Int(i as i64), RecordValue::Ref(head)])
            .unwrap();
        let cap = heap.stats().capacity;
        if *seen_caps.last().unwrap() != cap {
            seen_caps.push(cap);
        }
    }
    assert_eq!(heap.stats().capacity, MAX_RECORDS);
    assert_eq!(heap.stats().allocated, MAX_RECORDS);
    assert_eq!(
        seen_caps,
        vec![
            2, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536
        ]
    );

    // Slot 65,537 must be rejected with HeapCapacityExhausted.
    let err = heap
        .allocate(leaf, &[RecordValue::Int(999)])
        .expect_err("slot 65,537 must fail");
    assert!(
        err.contains("capacity exhausted"),
        "unexpected overflow error: {err}"
    );
    assert_eq!(heap.stats().allocated, MAX_RECORDS);

    // Verify full chain integrity from head (65,535) down to tail (0).
    let mut cur = head;
    for expected in (1..MAX_RECORDS).rev() {
        assert_eq!(heap.get(cur, 0).unwrap(), RecordValue::Int(expected as i64));
        let RecordValue::Ref(next) = heap.get(cur, 1).unwrap() else {
            panic!("expected ref link at {expected}");
        };
        cur = next;
    }
    assert_eq!(heap.get(cur, 0).unwrap(), RecordValue::Int(0));

    // Collecting with empty roots reclaims all 65,536 slots cleanly.
    let roots = ShadowRoots::new(&heap, 4).unwrap();
    let stats = heap.collect(&roots).unwrap();
    assert_eq!(stats.before, MAX_RECORDS);
    assert_eq!(stats.retained, 0);
    assert_eq!(stats.reclaimed, MAX_RECORDS);
    assert_eq!(heap.stats().allocated, 0);

    drop((roots, heap, process, _tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn large_graph_gc_reclaims_garbage_across_links_wide_overflow_and_ref_maps() {
    let (runtime, _tenant, process) = make_accounts(64 << 20, 64 << 20, 64 << 20);
    let mut heap = RecordHeap::new_elastic(&process, 2, 8_192, 4).unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    // 4-field wide record forces OverflowPool allocations (>1,024 live entries).
    let wide = heap
        .register_layout(&[
            FieldType::Int,
            FieldType::Ref,
            FieldType::Int,
            FieldType::Int,
        ])
        .unwrap();
    let container = heap
        .register_layout(&[FieldType::Ref, FieldType::Ref])
        .unwrap();

    // 1. Build 1,200 wide records chained together (>1,024 OverflowPool slots).
    let wide_count = 1_200usize;
    let tail = heap.allocate(leaf, &[RecordValue::Int(-1)]).unwrap();
    let mut wide_head = tail;
    for i in 0..wide_count {
        wide_head = heap
            .allocate(
                wide,
                &[
                    RecordValue::Int(i as i64),
                    RecordValue::Ref(wide_head),
                    RecordValue::Int((i * 3) as i64),
                    RecordValue::Int((i * 7) as i64),
                ],
            )
            .unwrap();
    }

    // 2. Build a 1,200-entry map<str, Record> (>2,400 live key+value slots).
    let map_entries = 1_200usize;
    let mut map_ref = None;
    for i in 0..map_entries {
        let key_text = format!("entry-key-{i:04}");
        let k = alloc_string(&mut heap, &key_text);
        let v = heap
            .allocate(leaf, &[RecordValue::Int((i * 11 + 5) as i64)])
            .unwrap();
        map_ref = Some(insert_str_ref_map(
            &mut heap, &process, map_ref, k, &key_text, v,
        ));
    }
    let map_ref = map_ref.unwrap();
    let root_obj = heap
        .allocate(
            container,
            &[RecordValue::Ref(wide_head), RecordValue::Ref(map_ref)],
        )
        .unwrap();

    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    roots.replace(&[Some(root_obj)]);

    // Expected live slots: root(1) + tail(1) + wide(1200) + map_slot(1) +
    // keys(1200) + vals(1200) = 3,603 live slots (> 1,024).
    // Intermediate map slots created during insertion (1,199) are unreachable garbage.
    let expected_live = 1 + 1 + wide_count + 1 + map_entries * 2;
    let minor = heap.collect_minor(&roots).unwrap();
    assert_eq!(minor.retained, expected_live);
    assert_eq!(minor.reclaimed, map_entries - 1);
    assert_eq!(heap.stats().allocated, expected_live);

    // Allocate 900 more unreachable garbage slots (wide records + strings) and run Major GC.
    let mut dead_refs = Vec::new();
    for i in 0..450usize {
        let dead_wide = heap
            .allocate(
                wide,
                &[
                    RecordValue::Int(i as i64),
                    RecordValue::Ref(tail),
                    RecordValue::Int(1),
                    RecordValue::Int(2),
                ],
            )
            .unwrap();
        let dead_str = alloc_string(&mut heap, &format!("garbage-str-{i}"));
        dead_refs.push(dead_wide);
        dead_refs.push(dead_str);
    }
    let major = heap.collect(&roots).unwrap();
    assert_eq!(major.retained, expected_live);
    assert_eq!(major.reclaimed, 900);
    assert_eq!(heap.stats().allocated, expected_live);
    for dead in dead_refs {
        assert!(heap.validate(dead).is_err());
    }

    // Verify all 1,200 wide records and all 1,200 map<str, Record> entries remain intact.
    let mut cur = wide_head;
    for expected in (0..wide_count).rev() {
        assert_eq!(heap.get(cur, 0).unwrap(), RecordValue::Int(expected as i64));
        assert_eq!(
            heap.get(cur, 2).unwrap(),
            RecordValue::Int((expected * 3) as i64)
        );
        assert_eq!(
            heap.get(cur, 3).unwrap(),
            RecordValue::Int((expected * 7) as i64)
        );
        let RecordValue::Ref(next) = heap.get(cur, 1).unwrap() else {
            panic!("expected wide ref");
        };
        cur = next;
    }
    assert_eq!(cur, tail);
    for i in 0..map_entries {
        let key = format!("entry-key-{i:04}");
        let val_ref = lookup_str_ref_map(&heap, map_ref, &key).expect("map key must survive GC");
        assert_eq!(
            heap.get(val_ref, 0).unwrap(),
            RecordValue::Int((i * 11 + 5) as i64)
        );
    }

    roots.replace(&[]);
    let final_gc = heap.collect(&roots).unwrap();
    assert_eq!(final_gc.retained, 0);
    assert_eq!(final_gc.reclaimed, expected_live);
    drop((roots, heap, process, _tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn emergency_worklist_overflow_rescan_and_emergency_mark_bits_mark_large_graph_with_map() {
    let (runtime, _tenant, process) = make_accounts(64 << 20, 64 << 20, 64 << 20);
    let mut heap = RecordHeap::new_elastic(&process, 2, 4_096, 5).unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let link = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();
    let container = heap
        .register_layout(&[FieldType::Ref, FieldType::Ref])
        .unwrap();

    // 1. Deep 400-node chain.
    let sentinel = heap.allocate(leaf, &[RecordValue::Int(0)]).unwrap();
    let mut chain = sentinel;
    for i in 0..400usize {
        chain = heap
            .allocate(link, &[RecordValue::Int(i as i64), RecordValue::Ref(chain)])
            .unwrap();
    }

    // 2. 700-entry map<str, Link(i, Leaf(i*13+7))>:
    //    `trace_map_window` pushes all 1,400 key+value slots before popping the
    //    worklist, deterministically overflowing the 1,024-entry emergency
    //    worklist. Values beyond entry ~512 are marked but dropped from the
    //    worklist, so their child `Leaf` nodes can ONLY survive if
    //    `CollectionPhase::Rescan` rediscovers and traces them completely.
    let map_count = 700usize;
    let mut map_ref = None;
    for i in 0..map_count {
        let key_text = format!("rescan-key-{i:03}");
        let k = alloc_string(&mut heap, &key_text);
        let child_leaf = heap
            .allocate(leaf, &[RecordValue::Int((i * 13 + 7) as i64)])
            .unwrap();
        let val_node = heap
            .allocate(
                link,
                &[RecordValue::Int(i as i64), RecordValue::Ref(child_leaf)],
            )
            .unwrap();
        map_ref = Some(insert_str_ref_map(
            &mut heap, &process, map_ref, k, &key_text, val_node,
        ));
    }
    let map_ref = map_ref.unwrap();

    let root = heap
        .allocate(
            container,
            &[RecordValue::Ref(chain), RecordValue::Ref(map_ref)],
        )
        .unwrap();

    // Collect intermediate map slots to establish exact live baseline.
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    roots.replace(&[Some(root)]);
    let baseline = heap.collect(&roots).unwrap();
    // root(1) + sentinel(1) + chain(400) + map(1) + 700 * (key + node + leaf) = 2,503 live slots.
    let expected_live = 1 + 1 + 400 + 1 + map_count * 3;
    assert_eq!(baseline.retained, expected_live);
    assert_eq!(heap.stats().capacity, 4_096);

    // Add 350 unreachable garbage slots (records + strings) and drop cached worklist.
    let mut garbage = Vec::new();
    for i in 0..175usize {
        garbage.push(heap.allocate(leaf, &[RecordValue::Int(i as i64)]).unwrap());
        garbage.push(alloc_string(&mut heap, &format!("oom-dead-{i}")));
    }
    heap.drop_worklist();

    // Force both EmergencyMarkBitsGuard and EmergencyWorklistGuard on this 4,096-slot heap.
    let mut collection = heap.begin_collection(&roots).unwrap();
    let words = heap.stats().capacity.div_ceil(64);
    collection.mark_bits = oom_reserve::MarkBits::Emergency(
        oom_reserve::EmergencyMarkBitsGuard::try_acquire(words)
            .expect("emergency mark bits available"),
    );
    collection.emergency_worklist =
        Some(oom_reserve::EmergencyWorklistGuard::try_acquire().expect("emergency wl available"));

    let mut saw_rescan = false;
    let mut chunks = 0usize;
    let stats = loop {
        if collection.phase == CollectionPhase::Rescan {
            saw_rescan = true;
        }
        chunks += 1;
        assert!(
            chunks < 200_000,
            "emergency rescan collection failed to terminate (possible map rescan loop)"
        );
        if let Some(done) = heap.collect_chunk(&roots, &mut collection) {
            break done;
        }
    };
    drop(collection);

    assert!(
        saw_rescan,
        "700-entry ref-map with 1,024 emergency worklist must trigger CollectionPhase::Rescan"
    );
    assert_eq!(stats.retained, expected_live);
    assert_eq!(stats.reclaimed, 350);
    assert_eq!(heap.stats().allocated, expected_live);

    // Verify all 700 map keys, value nodes, and their child leaves survived rescan.
    for i in 0..map_count {
        let key = format!("rescan-key-{i:03}");
        let val_node =
            lookup_str_ref_map(&heap, map_ref, &key).expect("map key must survive rescan");
        assert_eq!(heap.get(val_node, 0).unwrap(), RecordValue::Int(i as i64));
        let RecordValue::Ref(child_leaf) = heap.get(val_node, 1).unwrap() else {
            panic!("expected child leaf ref at entry {i}");
        };
        assert_eq!(
            heap.get(child_leaf, 0).unwrap(),
            RecordValue::Int((i * 13 + 7) as i64)
        );
    }
    for dead in garbage {
        assert!(heap.validate(dead).is_err());
    }

    // Emergency reserves were cleanly released on `Collection` drop.
    let mut wl_guards = Vec::new();
    let mut mb_guards = Vec::new();
    for _ in 0..4 {
        wl_guards.push(oom_reserve::EmergencyWorklistGuard::try_acquire().unwrap());
        mb_guards.push(oom_reserve::EmergencyMarkBitsGuard::try_acquire(words).unwrap());
    }
    drop((wl_guards, mb_guards));

    drop((roots, heap, process, _tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn grow_quota_failure_at_each_level_preserves_existing_references_and_accounting() {
    // Crossing 1,024 -> 2,048 charges extra slots + worklist + 3rd mark_bits bitmap.
    let cap_1024_bytes = RecordHeap::table_bytes(1024, 4) as u64;
    let cap_2048_bytes = RecordHeap::table_bytes(2048, 4) as u64;
    assert!(cap_2048_bytes > cap_1024_bytes);
    // Allow 1,024 slots plus small overhead, but deny the 1024 -> 2048 growth delta.
    let tight_limit = cap_1024_bytes + 4_096;
    let ample = 16 << 20;

    for (label, rt_b, tn_b, pr_b) in [
        ("process", ample, ample, tight_limit),
        ("tenant", ample, tight_limit, ample),
        ("runtime", tight_limit, ample, ample),
    ] {
        let (runtime, tenant, process) = make_accounts(rt_b, tn_b, pr_b);
        let mut heap = RecordHeap::new_elastic(&process, 2, 4_096, 4).unwrap();
        let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
        let link = heap
            .register_layout(&[FieldType::Int, FieldType::Ref])
            .unwrap();

        let mut head = heap.allocate(leaf, &[RecordValue::Int(0)]).unwrap();
        for i in 1..1_024usize {
            head = heap
                .allocate(link, &[RecordValue::Int(i as i64), RecordValue::Ref(head)])
                .unwrap();
        }
        assert_eq!(heap.stats().capacity, 1_024);
        assert_eq!(heap.stats().allocated, 1_024);

        let rt_before = runtime.used();
        let tn_before = tenant.used();
        let pr_before = process.used();

        // Slot 1,025 requires growing 1,024 -> 2,048 and must fail at `label` level.
        assert!(
            heap.allocate(leaf, &[RecordValue::Int(9999)]).is_err(),
            "{label}: 1024->2048 grow should fail under tight quota"
        );
        assert_eq!(runtime.used(), rt_before, "{label}: runtime usage drifted");
        assert_eq!(tenant.used(), tn_before, "{label}: tenant usage drifted");
        assert_eq!(process.used(), pr_before, "{label}: process usage drifted");
        assert_eq!(heap.stats().capacity, 1_024);
        assert_eq!(heap.stats().allocated, 1_024);

        // Every existing reference in the 1,024-node chain remains valid and intact.
        let mut cur = head;
        for expected in (1..1_024usize).rev() {
            assert_eq!(heap.get(cur, 0).unwrap(), RecordValue::Int(expected as i64));
            let RecordValue::Ref(next) = heap.get(cur, 1).unwrap() else {
                panic!("expected ref");
            };
            cur = next;
        }
        assert_eq!(heap.get(cur, 0).unwrap(), RecordValue::Int(0));

        drop((heap, process, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn compact_for_shrink_quota_failure_on_large_heap_aborts_atomically() {
    let limit = 8 << 20;
    let (runtime, _tenant, process) = make_accounts(limit, limit, limit);
    let mut heap = RecordHeap::new_elastic(&process, 2, 4_096, 4).unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let link = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();
    let holder = heap
        .register_layout(&[FieldType::Ref, FieldType::Ref, FieldType::Ref])
        .unwrap();

    // Fill low slots [0..2200) with temporary garbage so the heap grows to 4,096
    // and subsequent live objects land exclusively at high slots >= 2,200.
    for i in 0..2_200usize {
        let _ = heap.allocate(leaf, &[RecordValue::Int(i as i64)]).unwrap();
    }
    assert_eq!(heap.stats().capacity, 4_096);

    // Allocate live chain + two shared map<str, Record> snapshots at high slots (>= 2,200).
    let mut chain = heap.allocate(leaf, &[RecordValue::Int(100)]).unwrap();
    assert!(chain.slot >= 2_200);
    for i in 1..16usize {
        chain = heap
            .allocate(
                link,
                &[RecordValue::Int((100 + i) as i64), RecordValue::Ref(chain)],
            )
            .unwrap();
        assert!(chain.slot >= 2_200);
    }

    let mut snap_a = None;
    for i in 0..10usize {
        let key_text = format!("hi-key-{i:02}");
        let k = alloc_string(&mut heap, &key_text);
        let v = heap
            .allocate(leaf, &[RecordValue::Int((i * 10 + 1) as i64)])
            .unwrap();
        snap_a = Some(insert_str_ref_map(
            &mut heap, &process, snap_a, k, &key_text, v,
        ));
    }
    let snap_a = snap_a.unwrap();
    // Second snapshot shares the HAMT structure with `snap_a` + 2 extra keys.
    let mut snap_b = Some(snap_a);
    for i in 10..12usize {
        let key_text = format!("hi-key-{i:02}");
        let k = alloc_string(&mut heap, &key_text);
        let v = heap
            .allocate(leaf, &[RecordValue::Int((i * 10 + 1) as i64)])
            .unwrap();
        snap_b = Some(insert_str_ref_map(
            &mut heap, &process, snap_b, k, &key_text, v,
        ));
    }
    let snap_b = snap_b.unwrap();

    let root = heap
        .allocate(
            holder,
            &[
                RecordValue::Ref(chain),
                RecordValue::Ref(snap_a),
                RecordValue::Ref(snap_b),
            ],
        )
        .unwrap();
    assert!(root.slot >= 2_200);

    // Collect low-slot garbage; capacity stays at 4,096 while live objects sit above 2,200.
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    roots.replace(&[Some(root)]);
    let gc = heap.collect(&roots).unwrap();
    assert!(gc.reclaimed >= 2_200);
    assert_eq!(heap.stats().capacity, 4_096);
    assert!(heap.stats().allocated < 100);
    drop(roots);

    // Drain remaining process quota down to 256 bytes so `RemapTable::Heap` (~16 KiB) cannot allocate.
    let headroom = limit - process.used().bytes;
    let pin = process.reserve_bytes(headroom - 256).unwrap();
    let used_before = runtime.used();
    let mut root_opt = Some(root);
    assert!(
        !heap.compact_for_shrink(&mut root_opt),
        "compact_for_shrink must abort atomically when RemapTable::Heap admission fails"
    );
    assert_eq!(root_opt, Some(root));
    assert_eq!(runtime.used(), used_before);
    assert_eq!(heap.stats().capacity, 4_096);

    // Verify all high-slot references and both shared map snapshots are completely uncorrupted.
    let verify_state = |h: &RecordHeap, r: HeapRef| {
        let RecordValue::Ref(c_ref) = h.get(r, 0).unwrap() else {
            panic!("expected chain ref");
        };
        let RecordValue::Ref(a_ref) = h.get(r, 1).unwrap() else {
            panic!("expected snap_a ref");
        };
        let RecordValue::Ref(b_ref) = h.get(r, 2).unwrap() else {
            panic!("expected snap_b ref");
        };
        let mut cur = c_ref;
        for expected in (1..16usize).rev() {
            assert_eq!(
                h.get(cur, 0).unwrap(),
                RecordValue::Int((100 + expected) as i64)
            );
            let RecordValue::Ref(next) = h.get(cur, 1).unwrap() else {
                panic!("expected next");
            };
            cur = next;
        }
        assert_eq!(h.get(cur, 0).unwrap(), RecordValue::Int(100));
        for i in 0..10usize {
            let k = format!("hi-key-{i:02}");
            let va = lookup_str_ref_map(h, a_ref, &k).unwrap();
            let vb = lookup_str_ref_map(h, b_ref, &k).unwrap();
            assert_eq!(h.get(va, 0).unwrap(), RecordValue::Int((i * 10 + 1) as i64));
            assert_eq!(h.get(vb, 0).unwrap(), RecordValue::Int((i * 10 + 1) as i64));
        }
        for i in 10..12usize {
            let k = format!("hi-key-{i:02}");
            assert!(lookup_str_ref_map(h, a_ref, &k).is_none());
            let vb = lookup_str_ref_map(h, b_ref, &k).unwrap();
            assert_eq!(h.get(vb, 0).unwrap(), RecordValue::Int((i * 10 + 1) as i64));
        }
    };
    verify_state(&heap, root);

    // Release quota pin: now `RemapTable::Heap` succeeds, relocates high slots, and shrinks table.
    drop(pin);
    assert!(heap.compact_for_shrink(&mut root_opt));
    let relocated = root_opt.unwrap();
    assert!(
        relocated.slot < 100,
        "root should move to low slot, got {}",
        relocated.slot
    );
    assert!(heap.shrink_idle().unwrap());
    assert!(heap.stats().capacity < 256);
    verify_state(&heap, relocated);

    drop((heap, process, _tenant));
    assert_eq!(runtime.used(), Resources::default());
}
