use super::*;

#[test]
fn map_windows_match_index_order_and_both_collectors_retain_references() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = RecordHeap::new(&account, 256, 1).unwrap();
    let scalar = heap.register_layout(&[FieldType::Int]).unwrap();
    let empty = StoredMap::empty(map::MAP_FLAG_VAL_REF);
    let mut current = None;
    for key in 0..45 {
        let value = heap.allocate(scalar, &[RecordValue::Int(key)]).unwrap();
        let base = current
            .map(|reference| heap.map(reference).unwrap())
            .unwrap_or(&empty);
        let entry = map::MapEntry {
            hash: if key < 5 {
                42
            } else {
                map::hash_scalar_key(key as u64)
            },
            key: key as u64,
            value: value.encoded(),
        };
        let mut prepared = Some(
            PreparedMap::from_insert(base, entry, &account, &mut |left, right| Ok(left == right))
                .unwrap(),
        );
        let mut cursor = 0;
        loop {
            if let Some(reference) = heap.allocate_map_chunk(&mut prepared, &mut cursor).unwrap() {
                current = Some(reference);
                break;
            }
        }
    }
    let stored = heap.map(current.unwrap()).unwrap();
    let root = stored.root.as_ref().unwrap();
    for start in 0..=stored.len() {
        let mut window = Vec::new();
        root.visit_window(start, WORK_CHUNK, &mut |entry| window.push(*entry));
        let expected: Vec<_> = (start..start + WORK_CHUNK)
            .filter_map(|index| stored.entry_at(index))
            .collect();
        assert_eq!(window, expected);
    }
    let mut roots = ShadowRoots::new(&heap, 1).unwrap();
    roots.replace(&[current]);
    heap.collect_minor(&roots).unwrap();
    assert_eq!(heap.stats().allocated, 46);
    assert_eq!(heap.collect(&roots).unwrap().retained, 46);
    roots.replace(&[]);
    assert_eq!(heap.collect(&roots).unwrap().retained, 0);
    drop((roots, heap));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn map_updates_keep_full_hash_width_and_previous_versions() {
    let (runtime, heap, roots, _) = fixture();
    let mut equal = |left, right| Ok(left == right);
    let mut current = PreparedMap::empty(0);
    let hashes = [0, 1 << 63, 0, 16, 32, 64, 128, 256, 512, u64::MAX];
    for (key, hash) in hashes.into_iter().enumerate() {
        let key = key as u64;
        let entry = map::MapEntry {
            hash,
            key,
            value: key + 10,
        };
        current = PreparedMap::from_insert(&current.map, entry, &heap.account, &mut equal).unwrap();
    }
    let entry = map::MapEntry {
        hash: 1 << 63,
        key: 1,
        value: 99,
    };
    let changed = PreparedMap::from_insert(&current.map, entry, &heap.account, &mut equal).unwrap();
    let removed = PreparedMap::from_remove(&changed.map, 0, 2, &heap.account, &mut equal).unwrap();
    assert_eq!(changed.map.len(), hashes.len());
    assert_eq!(removed.map.len(), hashes.len() - 1);
    for (key, hash) in hashes.into_iter().enumerate() {
        let key = key as u64;
        let value = Some(key + 10);
        assert_eq!(current.map.lookup(hash, key, &mut equal), Ok(value));
        let updated = if key == 1 { Some(99) } else { value };
        assert_eq!(changed.map.lookup(hash, key, &mut equal), Ok(updated));
        assert_eq!(
            removed.map.lookup(hash, key, &mut equal),
            Ok(updated.filter(|_| key != 2))
        );
    }
    drop((removed, changed, current, roots, heap));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn single_state_root_grows_and_hibernates_without_external_storage() {
    let (runtime, mut heap, original, head) = fixture();
    drop(original);
    let mut roots = ShadowRoots::with_state_root(&heap).unwrap();
    let baseline = runtime.used();
    roots.replace(&[Some(head)]);
    let held = runtime
        .reserve_bytes(runtime.limit().bytes - baseline.bytes)
        .unwrap();
    assert_eq!(
        roots.try_replace_encoded(&[0; 2]),
        Err(RootReplaceError::Quota)
    );
    assert_eq!(roots.active_slice(), &[head.encoded()]);
    drop(held);
    assert_eq!(runtime.used(), baseline);
    assert_eq!(
        roots.charged_bytes(),
        std::mem::size_of::<ShadowRoots>() as u64
    );
    roots.try_replace_encoded(&[head.encoded(), 0]).unwrap();
    assert_eq!(runtime.used().bytes, baseline.bytes + 16);
    assert!(!roots.shrink_to_min());
    heap.collect(&roots).unwrap();
    roots.replace(&[]);
    assert!(roots.shrink_to_min());
    assert_eq!(
        roots.charged_bytes(),
        std::mem::size_of::<ShadowRoots>() as u64
    );
    roots.replace(&[Some(head)]);
    assert!(heap.collect(&roots).unwrap().retained > 0);
    drop((roots, heap));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn byte_leaf_ownership_transitive_roots_gc_and_generation_are_accounted() {
    let limit = Resources {
        bytes: 16 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let account = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new(&account, 64, 2).unwrap();
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    let baseline = runtime.used();
    let mut buffer = heap.prepare_bytes(MAX_BYTES).unwrap();
    buffer.as_mut_vec().resize(MAX_BYTES, 255);
    assert_eq!(runtime.used().bytes, baseline.bytes + MAX_BYTES as u64);
    let mut pending = Some(buffer);
    let bytes = heap
        .allocate_bytes_chunk(&mut pending, &mut 0)
        .unwrap()
        .unwrap();
    assert!(pending.is_none());
    assert_eq!(
        heap.stats().charged_bytes,
        baseline.bytes - roots.charged_bytes() + MAX_BYTES as u64
    );
    assert!(heap.get(bytes, 0).is_err());
    let linked = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();
    let parent = heap
        .allocate(linked, &[RecordValue::Int(1), RecordValue::Ref(bytes)])
        .unwrap();
    roots.replace(&[Some(parent)]);
    assert_eq!(heap.collect(&roots).unwrap().retained, 2);
    assert_eq!(heap.bytes(bytes).unwrap(), vec![255; MAX_BYTES]);
    assert!(heap.bytes(parent).is_err());
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    assert!(heap.bytes(bytes).is_err());
    assert_eq!(runtime.used(), baseline);
    let mut empty = Some(heap.prepare_bytes(0).unwrap());
    let current = heap
        .allocate_bytes_chunk(&mut empty, &mut 0)
        .unwrap()
        .unwrap();
    assert_ne!(current, bytes);
    assert!(heap.bytes(current).unwrap().is_empty());
    assert!(heap.prepare_bytes(MAX_BYTES + 1).is_err());
    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn byte_reservation_rejection_at_each_level_and_unpublished_drop_roll_back() {
    for level in 0..3 {
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let account = tenant.process(limits).unwrap();
        let mut heap = RecordHeap::new(&account, 1, 1).unwrap();
        let levels = [&runtime, &tenant, &account];
        let before = levels.map(|account| account.used());
        let guard = levels[level]
            .reserve(Resources {
                bytes: limits.bytes - before[level].bytes - 1,
                ..Resources::default()
            })
            .unwrap();
        let full = levels.map(|account| account.used());
        assert!(heap.prepare_bytes(2).is_err());
        assert_eq!(levels.map(|account| account.used()), full);
        drop(guard);
        let mut pending = heap.prepare_bytes(16).unwrap();
        pending.as_mut_vec().extend_from_slice(&[1; 8]);
        assert!(
            heap.allocate_bytes_chunk(&mut Some(pending), &mut 0)
                .is_err()
        );
        assert_eq!(levels.map(|account| account.used()), before);
        assert_eq!(heap.stats().allocated, 0);
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn byte_builder_cannot_transfer_its_original_heap_or_account_charge() {
    let limit = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let source_account = tenant.process(limit).unwrap();
    let target_account = tenant.process(limit).unwrap();
    let mut source = RecordHeap::new(&source_account, 1, 1).unwrap();
    let mut target = RecordHeap::new(&target_account, 1, 1).unwrap();
    let baseline = runtime.used();
    let target_before = target_account.used();
    let mut data = source.prepare_bytes(16).unwrap();
    data.as_mut_vec().resize(16, 7);
    let mut pending = Some(data);
    assert!(target.allocate_bytes_chunk(&mut pending, &mut 0).is_err());
    assert!(pending.is_some());
    assert_eq!(target_account.used(), target_before);
    assert_eq!(target.stats().allocated, 0);
    assert_eq!(runtime.used().bytes, baseline.bytes + 16);
    let reference = source
        .allocate_bytes_chunk(&mut pending, &mut 0)
        .unwrap()
        .unwrap();
    assert_eq!(source.bytes(reference).unwrap(), [7; 16]);
    assert!(pending.is_none());
    drop(source);
    drop(target);
    assert_eq!(runtime.used(), Resources::default());
}

pub(super) fn fixture() -> (ResourceAccount, RecordHeap, ShadowRoots, HeapRef) {
    let limit = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let account = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new(&account, 64, 2).unwrap();
    let scalar = heap.register_layout(&[FieldType::Int]).unwrap();
    let linked = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();
    let mut head = heap.allocate(scalar, &[RecordValue::Int(0)]).unwrap();
    for value in 1..32 {
        head = heap
            .allocate(linked, &[RecordValue::Int(value), RecordValue::Ref(head)])
            .unwrap();
    }
    for value in 32..64 {
        heap.allocate(scalar, &[RecordValue::Int(value)]).unwrap();
    }
    let mut roots = ShadowRoots::new(&heap, 1).unwrap();
    roots.replace(&[Some(head)]);
    (runtime, heap, roots, head)
}

#[test]
fn interrupted_collection_restarts_from_each_phase_with_live_graph_and_exact_counts() {
    for chunks in 0..15 {
        let (runtime, mut heap, roots, head) = fixture();
        let used = runtime.used();
        let mut collection = heap.begin_collection(&roots).unwrap();
        for _ in 0..chunks {
            let phase = collection.phase;
            let cursor = collection.cursor;
            let before = collection.marked_count();
            if heap.collect_chunk(&roots, &mut collection).is_some() {
                break;
            }
            if collection.phase == phase && phase != CollectionPhase::Trace {
                assert!(collection.cursor - cursor <= WORK_CHUNK);
            }
            if phase == CollectionPhase::Trace {
                assert!(collection.marked_count() - before <= WORK_CHUNK);
            }
            assert_eq!(
                heap.stats().allocated,
                heap.slots.iter().filter(|slot| slot.occupied).count()
            );
        }
        assert_eq!(heap.get(head, 0).unwrap(), RecordValue::Int(31));
        let stats = heap.collect(&roots).unwrap();
        assert_eq!(stats.retained, 32);
        assert_eq!(heap.stats().allocated, 32);
        assert_eq!(runtime.used(), used);
        drop((heap, roots));
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn chunked_sweep_retires_exhausted_generations_and_allocator_scans_fixed_windows() {
    let (runtime, mut heap, mut roots, _) = fixture();
    let scalar = heap.register_layout(&[FieldType::Int]).unwrap();
    heap.slots[63].generation = u32::MAX;
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.stats().retired, 1);
    assert_eq!(heap.stats().allocated, 0);
    let mut reference = None;
    for value in 0..63 {
        reference = Some(heap.allocate(scalar, &[RecordValue::Int(value)]).unwrap());
    }
    let mut cursor = 0;
    for expected in [16, 32, 48] {
        assert_eq!(
            heap.allocate_chunk(scalar, &[RecordValue::Int(99)], &mut cursor)
                .unwrap(),
            None
        );
        assert_eq!(cursor, expected);
    }
    assert!(
        heap.allocate_chunk(scalar, &[RecordValue::Int(99)], &mut cursor)
            .is_err()
    );
    roots.replace(&[reference]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().retired, 1);
    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn wide_leaf_record_recycling_reuses_overflow_fields_and_refunds_cleanly() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new(&process, 64, 4).unwrap();
    let wide = heap
        .register_layout(&[
            FieldType::Int,
            FieldType::Int,
            FieldType::Int,
            FieldType::Int,
        ])
        .unwrap();
    let mut current = heap
        .allocate(
            wide,
            &[
                RecordValue::Int(1),
                RecordValue::Int(2),
                RecordValue::Int(3),
                RecordValue::Int(4),
            ],
        )
        .unwrap();
    let after_first = heap.stats().charged_bytes;
    for step in 1..=128i64 {
        let next = heap
            .allocate(
                wide,
                &[
                    RecordValue::Int(step),
                    RecordValue::Int(step + 1),
                    RecordValue::Int(step + 2),
                    RecordValue::Int(step + 3),
                ],
            )
            .unwrap();
        heap.sweep_except_sole_leaf(next);
        current = next;
    }
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().collections, 0);
    // The first 4-field record uses the compact 16 B `OneSmall` overflow slab;
    // allocating a second live 4-field record promotes to a 2-slot `PoolSmall`
    // (`2 * SMALL_OVERFLOW_BYTES` = 32 B, +16 B over `OneSmall`).
    assert_eq!(
        heap.stats().charged_bytes,
        after_first + storage::SMALL_OVERFLOW_BYTES
    );
    assert_eq!(heap.get(current, 3).unwrap(), RecordValue::Int(131));
    heap.drop_spare_buffer();
    assert_eq!(heap.stats().charged_bytes, after_first);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn large_records_use_large_slab_pool_and_refund_cleanly() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();
    let mut heap = RecordHeap::new(&process, 32, 4).unwrap();
    let mut roots = ShadowRoots::new(&heap, 16).unwrap();
    let base_bytes = heap.stats().charged_bytes;
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let mut fields = [FieldType::Int; 16];
    fields[15] = FieldType::Ref;
    let large = heap.register_layout(&fields).unwrap();
    let mut handles = Vec::new();
    for i in 0..10i64 {
        let child = heap.allocate(leaf, &[RecordValue::Int(1000 + i)]).unwrap();
        let mut values = [RecordValue::Int(0); 16];
        values.fill(RecordValue::Int(i));
        values[15] = RecordValue::Ref(child);
        handles.push(heap.allocate(large, &values).unwrap());
    }
    assert!(heap.stats().charged_bytes >= base_bytes + 10 * storage::LARGE_OVERFLOW_BYTES);
    roots.replace(&[Some(handles[3]), Some(handles[8])]);
    let stats = heap.collect(&roots).unwrap();
    assert_eq!(stats.retained, 4);
    assert_eq!(
        heap.stats().charged_bytes,
        base_bytes + 3 * storage::LARGE_OVERFLOW_BYTES
    );
    for (rec, expected) in [(handles[3], 3i64), (handles[8], 8i64)] {
        assert_eq!(heap.get(rec, 0).unwrap(), RecordValue::Int(expected));
        assert_eq!(heap.get(rec, 14).unwrap(), RecordValue::Int(expected));
        let RecordValue::Ref(child) = heap.get(rec, 15).unwrap() else {
            panic!("expected large overflow ref field");
        };
        assert_eq!(
            heap.get(child, 0).unwrap(),
            RecordValue::Int(1000 + expected)
        );
    }
    heap.drop_spare_buffer();
    assert_eq!(
        heap.stats().charged_bytes,
        base_bytes + 2 * storage::LARGE_OVERFLOW_BYTES
    );
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.stats().charged_bytes, base_bytes);
    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn mixed_width_records_upgrade_overflow_pools_without_losing_fields() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();
    let mut heap = RecordHeap::new(&process, 16, 4).unwrap();
    let base_bytes = heap.stats().charged_bytes;
    let small = heap
        .register_layout(&[FieldType::Int, FieldType::Int, FieldType::Int])
        .unwrap();
    let full = heap.register_layout(&[FieldType::Int; 8]).unwrap();
    let large = heap.register_layout(&[FieldType::Int; 16]).unwrap();
    let first = heap
        .allocate(
            small,
            &[
                RecordValue::Int(1),
                RecordValue::Int(2),
                RecordValue::Int(3),
            ],
        )
        .unwrap();
    let second = heap.allocate(full, &[RecordValue::Int(7); 8]).unwrap();
    let third = heap.allocate(large, &[RecordValue::Int(9); 16]).unwrap();
    assert_eq!(heap.get(first, 2).unwrap(), RecordValue::Int(3));
    assert_eq!(heap.get(second, 7).unwrap(), RecordValue::Int(7));
    assert_eq!(heap.get(third, 15).unwrap(), RecordValue::Int(9));
    assert_eq!(
        heap.stats().charged_bytes,
        base_bytes + 4 * storage::LARGE_OVERFLOW_BYTES
    );
    heap.drop_spare_buffer();
    assert_eq!(
        heap.stats().charged_bytes,
        base_bytes + 3 * storage::LARGE_OVERFLOW_BYTES
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn nested_byte_views_keep_the_backing_alive_without_copying_or_exposing_other_bytes() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = RecordHeap::new(&account, 16, 4).unwrap();
    let mut data = heap.prepare_bytes(1024).unwrap();
    data.as_mut_vec().extend((0..1024).map(|index| index as u8));
    let source = heap
        .allocate_bytes_chunk(&mut Some(data), &mut 0)
        .unwrap()
        .unwrap();
    let ptr = heap.bytes(source).unwrap()[96..].as_ptr();
    assert!(heap.try_byte_view(source, 0, 256).is_none());
    let first = heap.try_byte_view(source, 32, 768).unwrap();
    let first = heap
        .allocate_bytes_chunk(&mut Some(first), &mut 0)
        .unwrap()
        .unwrap();
    let view = heap.try_byte_view(first, 64, 512).unwrap();
    let view = heap
        .allocate_bytes_chunk(&mut Some(view), &mut 0)
        .unwrap()
        .unwrap();
    let mut roots = ShadowRoots::new(&heap, 1).unwrap();
    roots.try_replace(&[Some(view)]).unwrap();
    heap.collect(&roots).unwrap();
    assert_eq!(heap.bytes(view).unwrap().as_ptr(), ptr);
    assert_eq!(heap.bytes(view).unwrap().len(), 512);
    assert!(heap.share_bytes(view, false).unwrap().is_none());
    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn shared_large_bytes_reuse_backing_storage_across_heaps_and_refund_cleanly() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let proc_a = tenant.process(limit).unwrap();
    let proc_b = tenant.process(limit).unwrap();
    let mut heap_a = RecordHeap::new(&proc_a, 16, 4).unwrap();
    let mut heap_b = RecordHeap::new(&proc_b, 16, 4).unwrap();

    let mut buf = heap_a.prepare_bytes(1024).unwrap();
    buf.as_mut_vec().resize(1024, 0xAB);
    let mut pending = Some(buf);
    let mut cursor = 0;
    let ref_a = heap_a
        .allocate_bytes_chunk(&mut pending, &mut cursor)
        .unwrap()
        .unwrap();

    let shared1 = heap_a.share_bytes(ref_a, false).unwrap().unwrap();
    let shared2 = heap_a.share_bytes(ref_a, false).unwrap().unwrap();
    assert!(Arc::ptr_eq(&shared1, &shared2));

    let shared_buf = heap_b.prepare_shared_bytes(shared1).unwrap();
    let mut pending_b = Some(shared_buf);
    let mut cursor_b = 0;
    let ref_b = heap_b
        .allocate_bytes_chunk(&mut pending_b, &mut cursor_b)
        .unwrap()
        .unwrap();
    assert_eq!(
        heap_a.bytes(ref_a).unwrap().as_ptr(),
        heap_b.bytes(ref_b).unwrap().as_ptr()
    );
    assert_eq!(heap_b.bytes(ref_b).unwrap(), &[0xAB; 1024]);

    drop(shared2);
    drop((heap_a, heap_b));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn elastic_heap_grows_on_demand_preserves_handles_and_shrinks_with_full_refund() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new_elastic(&process, 8, 64, 4).unwrap();
    let mut roots = ShadowRoots::new(&heap, 64).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    let initial_bytes = heap.stats().charged_bytes;
    assert_eq!(heap.stats().capacity, 8);

    let mut handles = Vec::new();
    for value in 0..20 {
        handles.push(heap.allocate(layout, &[RecordValue::Int(value)]).unwrap());
    }
    assert_eq!(heap.stats().capacity, 32);
    assert!(heap.stats().charged_bytes > initial_bytes);
    for (i, &h) in handles.iter().enumerate() {
        assert_eq!(heap.get(h, 0).unwrap(), RecordValue::Int(i as i64));
    }

    // Keep only the first 2 handles alive, collect, then shrink back to 8.
    roots.replace(&[Some(handles[0]), Some(handles[1])]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.stats().allocated, 2);
    assert!(heap.try_shrink().unwrap());
    assert_eq!(heap.stats().capacity, 16);
    assert!(heap.try_shrink().unwrap());
    assert_eq!(heap.stats().capacity, 8);
    assert_eq!(heap.stats().charged_bytes, initial_bytes);
    assert_eq!(heap.get(handles[0], 0).unwrap(), RecordValue::Int(0));
    assert_eq!(heap.get(handles[1], 0).unwrap(), RecordValue::Int(1));

    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn multi_slot_spare_buffer_pool_reuses_alternating_sizes_and_reclaims_cleanly() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new(&process, 16, 4).unwrap();
    let base_bytes = heap.stats().charged_bytes;

    let alloc_bytes = |heap: &mut RecordHeap, len: usize, byte: u8| -> HeapRef {
        let mut buf = heap
            .take_spare_bytes(len)
            .unwrap_or_else(|| heap.prepare_bytes(len).unwrap());
        buf.as_mut_vec().resize(len, byte);
        let mut pending = Some(buf);
        let mut cursor = 0;
        loop {
            if let Some(r) = heap
                .allocate_bytes_chunk(&mut pending, &mut cursor)
                .unwrap()
            {
                return r;
            }
        }
    };

    // Prime the multi-slot pool with 3 distinct sizes (64, 128, 256) via sole-leaf recycling.
    let _ = alloc_bytes(&mut heap, 64, 1);
    for &(len, tag) in &[(128, 2u8), (256, 3u8), (64, 4u8)] {
        let next = alloc_bytes(&mut heap, len, tag);
        heap.sweep_except_sole_leaf(next);
    }
    // Pool now holds 128 and 256 while 64 is live.
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().collections, 0);
    assert_eq!(heap.stats().charged_bytes, base_bytes + 64 + 128 + 256);

    // Alternating across all 3 sizes hits the pool on every step without dropping siblings.
    for round in 0..12usize {
        let len = match round % 3 {
            0 => 128,
            1 => 256,
            _ => 64,
        };
        assert!(
            heap.has_spare_buffers(),
            "pool should stay warm across alternating sizes"
        );
        let mut buf = heap
            .take_spare_bytes(len)
            .expect("exact size should hit multi-slot spare buffer pool");
        buf.as_mut_vec().resize(len, round as u8);
        let mut pending = Some(buf);
        let mut cursor = 0;
        let next = loop {
            if let Some(r) = heap
                .allocate_bytes_chunk(&mut pending, &mut cursor)
                .unwrap()
            {
                break r;
            }
        };
        heap.sweep_except_sole_leaf(next);
    }
    assert_eq!(heap.stats().collections, 0);
    assert_eq!(heap.stats().charged_bytes, base_bytes + 64 + 128 + 256);

    // FIFO eviction caps the pool at SPARE_BUFFER_SLOTS (4) entries.
    for size in [32usize, 48, 80, 96, 112] {
        let next = alloc_bytes(&mut heap, size, 0xAA);
        heap.sweep_except_sole_leaf(next);
    }
    // Live is 112; pool holds the 4 most recently recycled sizes (32, 48, 80, 96).
    assert_eq!(
        heap.stats().charged_bytes,
        base_bytes + 112 + 32 + 48 + 80 + 96
    );
    assert!(heap.take_spare_bytes(64).is_none());
    assert!(heap.take_spare_bytes(96).is_some());

    heap.drop_spare_buffer();
    assert!(!heap.has_spare_buffers());
    assert_eq!(heap.stats().charged_bytes, base_bytes + 112);

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn flat_overflow_pool_traces_overflow_refs_compacts_indices_and_refunds_on_gc() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new(&process, 32, 4).unwrap();
    let mut roots = ShadowRoots::new(&heap, 16).unwrap();
    let base_bytes = heap.stats().charged_bytes;
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let wide = heap
        .register_layout(&[
            FieldType::Int,
            FieldType::Int,
            FieldType::Int,
            FieldType::Ref,
            FieldType::Int,
            FieldType::Int,
        ])
        .unwrap();

    let mut handles = Vec::new();
    for i in 0..10i64 {
        let child = heap.allocate(leaf, &[RecordValue::Int(1000 + i)]).unwrap();
        let rec = heap
            .allocate(
                wide,
                &[
                    RecordValue::Int(i),
                    RecordValue::Int(i * 10),
                    RecordValue::Int(i * 100),
                    RecordValue::Ref(child),
                    RecordValue::Int(i * 1000),
                    RecordValue::Int(i * 10000),
                ],
            )
            .unwrap();
        handles.push(rec);
    }
    assert!(heap.stats().charged_bytes >= base_bytes + 10 * OVERFLOW_FIELD_BYTES);

    // Retain only two non-contiguous wide records (indices 3 and 8) and collect.
    roots.replace(&[Some(handles[3]), Some(handles[8])]);
    let stats = heap.collect(&roots).unwrap();
    assert_eq!(stats.retained, 4); // 2 wide records + 2 overflow-referenced leaf records
    // GC compacts OverflowPool down to live (2) + 1 warm spare = 3 entries.
    assert_eq!(
        heap.stats().charged_bytes,
        base_bytes + 3 * OVERFLOW_FIELD_BYTES
    );
    for (rec, expected) in [(handles[3], 3i64), (handles[8], 8i64)] {
        assert_eq!(heap.get(rec, 0).unwrap(), RecordValue::Int(expected));
        assert_eq!(heap.get(rec, 2).unwrap(), RecordValue::Int(expected * 100));
        let RecordValue::Ref(child) = heap.get(rec, 3).unwrap() else {
            panic!("expected overflow ref field");
        };
        assert_eq!(
            heap.get(child, 0).unwrap(),
            RecordValue::Int(1000 + expected)
        );
        assert_eq!(
            heap.get(rec, 5).unwrap(),
            RecordValue::Int(expected * 10000)
        );
    }

    // Dropping spares compacts OverflowPool down to exact live count (2).
    heap.drop_spare_buffer();
    assert_eq!(
        heap.stats().charged_bytes,
        base_bytes + 2 * OVERFLOW_FIELD_BYTES
    );

    // Clearing all roots drops OverflowPool completely on GC sweep.
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.stats().charged_bytes, base_bytes);
    assert!(!heap.has_spare_overflow());

    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn sweep_except_sole_leaf_reclaims_multiple_temporaries_and_compacts_buffer_pool() {
    let limits = Resources {
        bytes: 1 << 20,
        processes: 1,
        messages: 1,
        requests: 1,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();
    let mut heap = RecordHeap::new(&process, 8, 4).unwrap();
    let base_bytes = heap.stats().charged_bytes;

    let alloc_bytes = |heap: &mut RecordHeap, len: usize, fill: u8| -> HeapRef {
        let mut buf = heap.prepare_bytes(len).unwrap();
        buf.as_mut_vec().resize(len, fill);
        let mut pending = Some(buf);
        let mut cursor = 0;
        loop {
            if let Some(r) = heap
                .allocate_bytes_chunk(&mut pending, &mut cursor)
                .unwrap()
            {
                return r;
            }
        }
    };

    let init = alloc_bytes(&mut heap, 256, 0);
    let tmp1 = alloc_bytes(&mut heap, 4096, 1);
    let tmp2 = alloc_bytes(&mut heap, 4096, 2);
    let live = alloc_bytes(&mut heap, 4096, 3);
    assert_eq!(heap.stats().allocated, 4);

    // Sweeping with `live` as the sole leaf root reclaims all 3 dead temporaries
    // without running a full GC cycle.
    heap.sweep_except_sole_leaf(live);
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().collections, 0);
    assert!(heap.bytes(init).is_err());
    assert!(heap.bytes(tmp1).is_err());
    assert!(heap.bytes(tmp2).is_err());
    assert_eq!(heap.bytes(live).unwrap()[0], 3);
    assert!(heap.has_spare_buffers());

    // Dropping spares frees spare buffers and compacts BufferPool down to 1 live slot.
    heap.drop_spare_buffer();
    assert!(!heap.has_spare_buffers());
    assert_eq!(heap.stats().charged_bytes, base_bytes + 4096);
    assert_eq!(heap.bytes(live).unwrap()[0], 3);

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn in_place_string_append_and_slack_shrink_charge_exact_capacity() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new(&process, 16, 4).unwrap();
    let base_bytes = heap.stats().charged_bytes;

    let len = 32usize;
    let mut buf = heap.prepare_bytes(len).unwrap();
    buf.as_mut_vec().resize(len, b'a');
    let mut pending = Some(buf);
    let reference = loop {
        if let Some(r) = heap
            .allocate_string_chunk(&mut pending, len, &mut 0)
            .unwrap()
        {
            break r;
        }
    };
    assert_eq!(heap.stats().charged_bytes, base_bytes + len as u64);

    // First growth doubles capacity to max(2 * 32, 64) = 64: charged +32.
    let next = heap
        .try_append_string_in_place(reference, &[b'b'; 8], 8)
        .unwrap()
        .expect("unique slot should accept in-place append");
    assert_eq!(heap.stats().charged_bytes, base_bytes + 64);
    // Appending within the reserved capacity charges nothing more.
    let next = heap
        .try_append_string_in_place(next, &[b'c'; 20], 20)
        .unwrap()
        .expect("append fits inside reserved capacity");
    assert_eq!(heap.stats().charged_bytes, base_bytes + 64);

    // Commit-time slack shrink refunds capacity minus the exact length.
    assert!(heap.shrink_string_slack(next));
    assert_eq!(heap.stats().charged_bytes, base_bytes + 60);
    assert!(!heap.shrink_string_slack(next));

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slot_capacity_includes_room_to_grow_but_not_a_full_table_at_its_ceiling() {
    let limit = Resources {
        bytes: 1 << 20,
        processes: 4,
        messages: 4,
        requests: 4,
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let process = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new_elastic(&process, 2, 4, 4).unwrap();
    let layout = heap.register_layout(&[FieldType::Int]).unwrap();
    assert!(heap.has_free_slot() && heap.has_slot_capacity());
    for value in 0..2 {
        heap.allocate(layout, &[RecordValue::Int(value)]).unwrap();
    }
    // Both initial slots are used, but the table can still double to 4.
    assert!(!heap.has_free_slot());
    assert!(heap.has_slot_capacity());
    for value in 2..4 {
        heap.allocate(layout, &[RecordValue::Int(value)]).unwrap();
    }
    assert_eq!(heap.stats().capacity, 4);
    assert!(!heap.has_free_slot() && !heap.has_slot_capacity());
}
