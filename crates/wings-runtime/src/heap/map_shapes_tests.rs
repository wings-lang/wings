use std::hint::black_box;
use std::time::Instant;

use super::map::{
    FNV_OFFSET, MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry, NodeKind, fnv1a_finish, fnv1a_update,
    hash_scalar_key,
};
use super::*;

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(sorted.len().saturating_sub(1) * pct) / 100]
}

fn make_heap(max_capacity: usize) -> (ResourceAccount, ResourceAccount, RecordHeap) {
    let limits = Resources {
        bytes: 16 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let heap = RecordHeap::new(&account, max_capacity, 4).unwrap();
    (runtime, account, heap)
}

fn commit_map(heap: &mut RecordHeap, prepared: PreparedMap) -> HeapRef {
    let mut pending = Some(prepared);
    let mut cursor = 0;
    loop {
        if let Some(r) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
            return r;
        }
    }
}

fn insert_scalar(
    heap: &mut RecordHeap,
    account: &ResourceAccount,
    current: Option<HeapRef>,
    key: u64,
    value: u64,
) -> HeapRef {
    let next = {
        let empty = StoredMap::empty(0);
        let base = current.map(|r| heap.map(r).unwrap()).unwrap_or(&empty);
        let mut eq = |a: u64, b: u64| Ok(a == b);
        PreparedMap::from_insert(
            base,
            MapEntry {
                hash: hash_scalar_key(key),
                key,
                value,
            },
            account,
            &mut eq,
        )
        .unwrap()
    };
    commit_map(heap, next)
}

fn remove_scalar(
    heap: &mut RecordHeap,
    account: &ResourceAccount,
    current: HeapRef,
    key: u64,
) -> HeapRef {
    let next = {
        let base = heap.map(current).unwrap();
        let mut eq = |a: u64, b: u64| Ok(a == b);
        PreparedMap::from_remove(base, hash_scalar_key(key), key, account, &mut eq).unwrap()
    };
    commit_map(heap, next)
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

fn verify_traversal_and_bench_scalar(
    label: &str,
    heap: &RecordHeap,
    map_ref: HeapRef,
    hit_keys: &[u64],
    miss_keys: &[u64],
) {
    let stored = heap.map(map_ref).unwrap();
    let len = stored.len();
    assert_eq!(len, hit_keys.len());

    // Individual lookup hit latency samples.
    let mut hit_ns = Vec::with_capacity(hit_keys.len() * 8);
    let mut eq = |a: u64, b: u64| Ok(a == b);
    for _ in 0..8 {
        for &k in hit_keys {
            let h = hash_scalar_key(k);
            let t0 = Instant::now();
            let found = stored.lookup(h, k, &mut eq).unwrap();
            hit_ns.push(t0.elapsed().as_nanos() as u64);
            assert!(black_box(found).is_some());
        }
    }
    hit_ns.sort_unstable();

    // Individual lookup miss latency samples.
    let mut miss_ns = Vec::with_capacity(miss_keys.len() * 8);
    for _ in 0..8 {
        for &k in miss_keys {
            let h = hash_scalar_key(k);
            let t0 = Instant::now();
            let found = stored.lookup(h, k, &mut eq).unwrap();
            miss_ns.push(t0.elapsed().as_nanos() as u64);
            assert!(black_box(found).is_none());
        }
    }
    miss_ns.sort_unstable();

    // Verify entry_at vs visit_window (read_window) order consistency.
    let mut by_entry_at = Vec::with_capacity(len);
    let t_ea = Instant::now();
    for i in 0..len {
        let entry = stored.entry_at(i).unwrap();
        by_entry_at.push((entry.key, entry.value));
    }
    let entry_at_ns = t_ea.elapsed().as_nanos() as u64;

    let mut by_window = Vec::with_capacity(len);
    let mut buf = [(0u64, 0u64); 16];
    let t_vw = Instant::now();
    let mut offset = 0;
    while offset < len {
        let n = stored.read_window(offset, &mut buf);
        assert!(n > 0);
        by_window.extend_from_slice(&buf[..n]);
        offset += n;
    }
    let window_ns = t_vw.elapsed().as_nanos() as u64;
    assert_eq!(by_entry_at, by_window, "{label}: traversal order mismatch");

    let kind = stored.root.as_ref().map(|r| r.kind());
    let map_bytes = heap.charge_breakdown().map_charged_bytes;
    eprintln!(
        "map_shape[{label}]: len={len} root={kind:?} map_bytes={map_bytes} hit_p50={}ns hit_p99={}ns miss_p50={}ns miss_p99={}ns entry_at={:.1}ns/e visit_window={:.1}ns/e",
        percentile(&hit_ns, 50),
        percentile(&hit_ns, 99),
        percentile(&miss_ns, 50),
        percentile(&miss_ns, 99),
        entry_at_ns as f64 / len.max(1) as f64,
        window_ns as f64 / len.max(1) as f64,
    );
}

#[test]
fn map_shapes_flat_branch_sparse_dense_mixed_and_snapshots() {
    // 1. 8-entry Flat vs 9-entry Branch transition.
    let (runtime, account, mut heap) = make_heap(1024);
    let mut m8 = None;
    for k in 0..8u64 {
        m8 = Some(insert_scalar(&mut heap, &account, m8, k, k * 10));
    }
    let m8 = m8.unwrap();
    assert_eq!(
        heap.map(m8).unwrap().root.as_ref().unwrap().kind(),
        NodeKind::Flat
    );
    let m9 = insert_scalar(&mut heap, &account, Some(m8), 8, 80);
    assert_eq!(
        heap.map(m9).unwrap().root.as_ref().unwrap().kind(),
        NodeKind::Branch
    );
    let miss: Vec<u64> = (10_000..10_064).collect();
    verify_traversal_and_bench_scalar("flat_8", &heap, m8, &(0..8).collect::<Vec<_>>(), &miss);
    verify_traversal_and_bench_scalar("branch_9", &heap, m9, &(0..9).collect::<Vec<_>>(), &miss);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());

    // 2. Sparse branch (32 keys) vs Dense branch (256 keys).
    for (label, count) in [("sparse_32", 32u64), ("dense_256", 256u64)] {
        let (runtime, account, mut heap) = make_heap(1024);
        let mut roots = ShadowRoots::new(&heap, 8).unwrap();
        let mut cur = None;
        for k in 0..count {
            cur = Some(insert_scalar(&mut heap, &account, cur, k, k * 3));
        }
        let cur = cur.unwrap();
        roots.replace(&[Some(cur)]);
        heap.collect(&roots).unwrap();
        let hits: Vec<u64> = (0..count).collect();
        verify_traversal_and_bench_scalar(label, &heap, cur, &hits, &miss);
        drop((roots, heap));
        assert_eq!(runtime.used(), Resources::default());
    }

    // 3. Mixed insert/remove (insert 128, remove 64 evens, insert 32 new -> 96 entries).
    {
        let (runtime, account, mut heap) = make_heap(1024);
        let mut roots = ShadowRoots::new(&heap, 8).unwrap();
        let mut cur = None;
        for k in 0..128u64 {
            cur = Some(insert_scalar(&mut heap, &account, cur, k, k));
        }
        let mut cur = cur.unwrap();
        for k in (0..128u64).step_by(2) {
            cur = remove_scalar(&mut heap, &account, cur, k);
        }
        for k in 200..232u64 {
            cur = insert_scalar(&mut heap, &account, Some(cur), k, k);
        }
        roots.replace(&[Some(cur)]);
        heap.collect(&roots).unwrap();
        let mut expected_keys: Vec<u64> = (1..128u64).step_by(2).collect();
        expected_keys.extend(200..232u64);
        verify_traversal_and_bench_scalar("mixed_96", &heap, cur, &expected_keys, &miss);
        drop((roots, heap));
        assert_eq!(runtime.used(), Resources::default());
    }

    // 4. Multi-round held snapshots + release accounting check.
    {
        let (runtime, account, mut heap) = make_heap(1024);
        let mut roots = ShadowRoots::new(&heap, 16).unwrap();
        let mut cur = None;
        for k in 0..64u64 {
            cur = Some(insert_scalar(&mut heap, &account, cur, k, k));
        }
        let mut cur = cur.unwrap();
        let mut snapshots = Vec::new();
        for round in 1..=4u64 {
            for k in 0..32u64 {
                cur = insert_scalar(&mut heap, &account, Some(cur), k, round * 1000 + k);
            }
            snapshots.push(cur);
        }
        let root_list: Vec<Option<HeapRef>> = snapshots.iter().copied().map(Some).collect();
        roots.replace(&root_list);
        heap.collect(&roots).unwrap();
        let charged_with_4_snaps = heap.charge_breakdown().map_charged_bytes;
        // Verify every historical snapshot preserved its round values.
        let mut eq = |a: u64, b: u64| Ok(a == b);
        for (idx, &snap) in snapshots.iter().enumerate() {
            let round = (idx + 1) as u64;
            assert_eq!(
                heap.map(snap)
                    .unwrap()
                    .lookup(hash_scalar_key(5), 5, &mut eq)
                    .unwrap(),
                Some(round * 1000 + 5)
            );
        }
        // Drop old snapshots, keep only latest, and verify map_charged_bytes drops.
        let latest = *snapshots.last().unwrap();
        roots.replace(&[Some(latest)]);
        heap.collect(&roots).unwrap();
        let charged_after_release = heap.charge_breakdown().map_charged_bytes;
        assert!(charged_after_release < charged_with_4_snaps);
        eprintln!(
            "map_snapshots: 4_snaps_bytes={charged_with_4_snaps} after_release_bytes={charged_after_release}"
        );
        drop((roots, heap));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn map_shapes_string_keys_and_ref_values_with_gc_tracing() {
    let (runtime, account, mut heap) = make_heap(1024);
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let mut roots = ShadowRoots::new(&heap, 16).unwrap();
    let flags = MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF;

    let mut key_texts = Vec::new();
    let mut key_refs = Vec::new();
    let mut cur: Option<HeapRef> = None;
    let count = 64usize;
    for i in 0..count {
        let text = format!("key-entry-{i:04}");
        let k_ref = alloc_string(&mut heap, &text);
        let v_ref = heap
            .allocate(leaf, &[RecordValue::Int(i as i64 * 100)])
            .unwrap();
        let h = hash_str(&text);
        let next = {
            let empty = StoredMap::empty(flags);
            let base = cur.map(|r| heap.map(r).unwrap()).unwrap_or(&empty);
            let mut eq = |left: u64, right: u64| {
                let lr = heap.import_reference(left).map_err(|_| 1u32)?;
                let rr = heap.import_reference(right).map_err(|_| 1u32)?;
                Ok(heap.string_bytes(lr).map_err(|_| 1u32)?
                    == heap.string_bytes(rr).map_err(|_| 1u32)?)
            };
            PreparedMap::from_insert(
                base,
                MapEntry {
                    hash: h,
                    key: k_ref.encoded(),
                    value: v_ref.encoded(),
                },
                &account,
                &mut eq,
            )
            .unwrap()
        };
        cur = Some(commit_map(&mut heap, next));
        key_texts.push(text);
        key_refs.push(k_ref);
    }
    let map_ref = cur.unwrap();
    roots.replace(&[Some(map_ref)]);

    // Full GC trace timing.
    let t_full = Instant::now();
    let full_stats = heap.collect(&roots).unwrap();
    let full_gc_ns = t_full.elapsed().as_nanos() as u64;
    assert_eq!(full_stats.retained, 1 + count * 2); // 1 map + 64 string keys + 64 leaf values

    // Allocate young garbage and time minor GC tracing.
    for i in 0..64i64 {
        let _ = heap.allocate(leaf, &[RecordValue::Int(i)]).unwrap();
    }
    let t_minor = Instant::now();
    let minor_stats = heap
        .collect_minor_slice(roots.active_slice(), 0, &mut None)
        .unwrap();
    let minor_gc_ns = t_minor.elapsed().as_nanos() as u64;
    assert_eq!(minor_stats.reclaimed, 64);

    // Individual lookup hit/miss latencies for string keys.
    let miss_texts: Vec<String> = (1000..1032).map(|i| format!("miss-entry-{i:04}")).collect();
    let miss_refs: Vec<HeapRef> = miss_texts
        .iter()
        .map(|s| alloc_string(&mut heap, s))
        .collect();
    let stored = heap.map(map_ref).unwrap();
    let mut hit_ns = Vec::with_capacity(count * 4);
    let mut miss_ns = Vec::with_capacity(miss_refs.len() * 4);
    for _ in 0..4 {
        for (text, &k_ref) in key_texts.iter().zip(&key_refs) {
            let h = hash_str(text);
            let t0 = Instant::now();
            let mut eq = |left: u64, right: u64| {
                let lr = heap.import_reference(left).map_err(|_| 1u32)?;
                let rr = heap.import_reference(right).map_err(|_| 1u32)?;
                Ok(heap.string_bytes(lr).map_err(|_| 1u32)?
                    == heap.string_bytes(rr).map_err(|_| 1u32)?)
            };
            let found = stored.lookup(h, k_ref.encoded(), &mut eq).unwrap();
            hit_ns.push(t0.elapsed().as_nanos() as u64);
            assert!(black_box(found).is_some());
        }
        for (text, &m_ref) in miss_texts.iter().zip(&miss_refs) {
            let h = hash_str(text);
            let t0 = Instant::now();
            let mut eq = |left: u64, right: u64| {
                let lr = heap.import_reference(left).map_err(|_| 1u32)?;
                let rr = heap.import_reference(right).map_err(|_| 1u32)?;
                Ok(heap.string_bytes(lr).map_err(|_| 1u32)?
                    == heap.string_bytes(rr).map_err(|_| 1u32)?)
            };
            let found = stored.lookup(h, m_ref.encoded(), &mut eq).unwrap();
            miss_ns.push(t0.elapsed().as_nanos() as u64);
            assert!(black_box(found).is_none());
        }
    }
    hit_ns.sort_unstable();
    miss_ns.sort_unstable();

    // Traversal order consistency.
    let by_entry_at: Vec<(u64, u64)> = (0..count)
        .map(|i| {
            let e = stored.entry_at(i).unwrap();
            (e.key, e.value)
        })
        .collect();
    let mut by_window = Vec::with_capacity(count);
    let mut buf = [(0u64, 0u64); 16];
    let mut offset = 0;
    while offset < count {
        let n = stored.read_window(offset, &mut buf);
        by_window.extend_from_slice(&buf[..n]);
        offset += n;
    }
    assert_eq!(by_entry_at, by_window);

    let charged_live = heap.charge_breakdown().map_charged_bytes;
    eprintln!(
        "map_shape[str_ref_64]: map_bytes={charged_live} hit_p50={}ns hit_p99={}ns miss_p50={}ns miss_p99={}ns full_gc={}ns minor_gc={}ns",
        percentile(&hit_ns, 50),
        percentile(&hit_ns, 99),
        percentile(&miss_ns, 50),
        percentile(&miss_ns, 99),
        full_gc_ns,
        minor_gc_ns,
    );

    // Release map and verify complete refund.
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.charge_breakdown().map_charged_bytes, 0);
    drop((roots, heap));
    assert_eq!(runtime.used(), Resources::default());
}
