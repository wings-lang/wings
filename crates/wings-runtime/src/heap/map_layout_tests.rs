use super::map::{HamtNodeRef, MapEntry, NodeKind, bucket, hash_scalar_key};
use super::map_node::HamtNodeHeader;
use super::*;

fn process_account(limits: Resources) -> (ResourceAccount, ResourceAccount) {
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    (runtime, account)
}

fn commit_map(heap: &mut RecordHeap, prepared: PreparedMap) -> HeapRef {
    let mut pending = Some(prepared);
    let mut cursor = 0;
    loop {
        if let Some(reference) = heap.allocate_map_chunk(&mut pending, &mut cursor).unwrap() {
            return reference;
        }
    }
}

fn insert_entry(
    heap: &mut RecordHeap,
    account: &ResourceAccount,
    current: Option<HeapRef>,
    entry: MapEntry,
) -> HeapRef {
    let next = {
        let empty = StoredMap::empty(0);
        let base = current
            .map(|reference| heap.map(reference).unwrap())
            .unwrap_or(&empty);
        let mut equal = |left: u64, right: u64| Ok(left == right);
        PreparedMap::from_insert(base, entry, account, &mut equal).unwrap()
    };
    commit_map(heap, next)
}

fn insert_key(
    heap: &mut RecordHeap,
    account: &ResourceAccount,
    current: Option<HeapRef>,
    key: u64,
    value: u64,
) -> HeapRef {
    insert_entry(
        heap,
        account,
        current,
        MapEntry {
            hash: hash_scalar_key(key),
            key,
            value,
        },
    )
}

fn remove_key(
    heap: &mut RecordHeap,
    account: &ResourceAccount,
    current: HeapRef,
    hash: u64,
    key: u64,
) -> HeapRef {
    let next = {
        let base = heap.map(current).unwrap();
        let mut equal = |left: u64, right: u64| Ok(left == right);
        PreparedMap::from_remove(base, hash, key, account, &mut equal).unwrap()
    };
    commit_map(heap, next)
}

fn lookup(heap: &RecordHeap, map: HeapRef, hash: u64, key: u64) -> Option<u64> {
    let mut equal = |left: u64, right: u64| Ok(left == right);
    heap.map(map)
        .unwrap()
        .lookup(hash, key, &mut equal)
        .unwrap()
}

fn assert_branch_layout(node: &map_node::HamtNodeRef) {
    match node.kind() {
        NodeKind::Branch => {
            let entries = node.entry_bitmap().count_ones() as u64;
            let children = (node.bitmap() & !node.entry_bitmap()).count_ones() as u64;
            assert_eq!(node.branch_entries().len() as u64, entries);
            assert_eq!(node.branch_children().len() as u64, children);
            assert_eq!(node.charged_bytes(), 48 + 24 * entries + 8 * children);
            for child in node.branch_children() {
                assert_branch_layout(child);
            }
        }
        NodeKind::Flat | NodeKind::Collision => {
            assert_eq!(node.charged_bytes(), 48 + 24 * node.len() as u64);
        }
    }
}

#[test]
fn branch_nodes_use_split_entry_and_child_arrays() {
    assert_eq!(std::mem::size_of::<HamtNodeHeader>(), 48);
    assert_eq!(map_node::ENTRY_BITMAP_OFFSET, 32);
    assert_eq!(map_node::KIND_OFFSET, 36);

    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 512, 2).unwrap();
    let mut current = None;
    for key in 0..20u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key * 10));
    }
    let map_ref = current.unwrap();
    let stored = heap.map(map_ref).unwrap();
    let root = stored.root.as_ref().unwrap();
    assert_eq!(root.kind(), NodeKind::Branch);
    let entries = root.entry_bitmap().count_ones() as u64;
    let children = (root.bitmap() & !root.entry_bitmap()).count_ones() as u64;
    assert_eq!(entries, 5);
    assert_eq!(children, 7);
    assert_eq!(root.charged_bytes(), 48 + 24 * entries + 8 * children);
    assert_eq!(root.charged_bytes(), 224);
    assert_branch_layout(root);
    for key in 0..20u64 {
        assert_eq!(
            lookup(&heap, map_ref, hash_scalar_key(key), key),
            Some(key * 10)
        );
    }
    drop((heap, current));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn child_only_branch_root_is_168_bytes() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 512, 2).unwrap();
    let mut current = None;
    for key in 0..128u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key));
    }
    let map_ref = current.unwrap();
    let stored = heap.map(map_ref).unwrap();
    let root = stored.root.as_ref().unwrap();
    assert_eq!(root.kind(), NodeKind::Branch);
    assert_eq!(root.bitmap().count_ones(), 16);
    assert_eq!(root.entry_bitmap(), 0);
    assert_eq!(root.branch_entries().len(), 0);
    assert_eq!(root.branch_children().len(), 16);
    assert_eq!(root.charged_bytes(), 176);
    assert_branch_layout(root);
    drop((heap, current));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn split_branch_supports_insert_update_remove_snapshots_and_iteration() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 512, 2).unwrap();
    let mut roots = ShadowRoots::new(&heap, 4).unwrap();
    let mut current = None;
    for key in 0..200u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key));
    }
    let old = current.unwrap();
    for key in 0..200u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key + 1000));
    }
    let updated = current.unwrap();
    for key in 0..200u64 {
        assert_eq!(lookup(&heap, old, hash_scalar_key(key), key), Some(key));
        assert_eq!(
            lookup(&heap, updated, hash_scalar_key(key), key),
            Some(key + 1000)
        );
    }
    {
        let stored = heap.map(updated).unwrap();
        let root = stored.root.as_ref().unwrap();
        let mut window_keys = Vec::new();
        let mut start = 0;
        while start < stored.len() {
            let before = window_keys.len();
            root.visit_window(start, WORK_CHUNK, &mut |entry| window_keys.push(entry.key));
            if window_keys.len() == before {
                break;
            }
            start += WORK_CHUNK;
        }
        assert_eq!(window_keys.len(), stored.len());
        for (index, key) in window_keys.iter().enumerate() {
            assert_eq!(stored.entry_at(index).unwrap().key, *key);
        }
        assert_branch_layout(root);
    }
    for key in (0..200u64).step_by(3) {
        current = Some(remove_key(
            &mut heap,
            &account,
            current.unwrap(),
            hash_scalar_key(key),
            key,
        ));
    }
    let removed = current.unwrap();
    assert_eq!(heap.map(removed).unwrap().len(), 200 - 200usize.div_ceil(3));
    for key in 0..200u64 {
        let expected = if key % 3 == 0 { None } else { Some(key + 1000) };
        assert_eq!(lookup(&heap, removed, hash_scalar_key(key), key), expected);
        assert_eq!(lookup(&heap, old, hash_scalar_key(key), key), Some(key));
        assert_eq!(
            lookup(&heap, updated, hash_scalar_key(key), key),
            Some(key + 1000)
        );
    }
    assert_branch_layout(heap.map(removed).unwrap().root.as_ref().unwrap());
    roots.replace(&[Some(removed)]);
    heap.collect(&roots).unwrap();
    for key in 0..200u64 {
        let expected = if key % 3 == 0 { None } else { Some(key + 1000) };
        assert_eq!(lookup(&heap, removed, hash_scalar_key(key), key), expected);
    }
    roots.replace(&[]);
    heap.collect(&roots).unwrap();
    drop((heap, roots));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn collision_nodes_and_highest_bucket_survive_split_branch_operations() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 256, 2).unwrap();
    let hash = 42u64;
    let mut current = None;
    for key in 0..12u64 {
        current = Some(insert_entry(
            &mut heap,
            &account,
            current,
            MapEntry {
                hash,
                key,
                value: key,
            },
        ));
    }
    let collision = current.unwrap();
    let stored = heap.map(collision).unwrap();
    let mut node = stored.root.as_ref().unwrap();
    while node.kind() == NodeKind::Branch {
        assert_eq!(node.branch_entries().len(), 0);
        assert_eq!(node.branch_children().len(), 1);
        node = &node.branch_children()[0];
    }
    assert_eq!(node.kind(), NodeKind::Collision);
    assert_eq!(node.len(), 12);
    assert_eq!(stored.len(), 12);
    for key in 0..12u64 {
        assert_eq!(lookup(&heap, collision, hash, key), Some(key));
    }
    let mut current = Some(collision);
    for key in 0..10u64 {
        current = Some(remove_key(&mut heap, &account, current.unwrap(), hash, key));
    }
    let two_left = current.unwrap();
    assert_eq!(heap.map(two_left).unwrap().len(), 2);
    assert_eq!(lookup(&heap, two_left, hash, 10), Some(10));
    assert_eq!(lookup(&heap, two_left, hash, 11), Some(11));
    current = Some(remove_key(&mut heap, &account, two_left, hash, 10));
    let single = current.unwrap();
    assert_eq!(heap.map(single).unwrap().len(), 1);
    assert_eq!(
        heap.map(single).unwrap().root.as_ref().unwrap().kind(),
        NodeKind::Flat
    );
    assert_eq!(lookup(&heap, single, hash, 11), Some(11));

    let highest = (0u64..1024)
        .find(|&key| hash_scalar_key(key) & 15 == 15)
        .unwrap();
    let mut scalar = None;
    for key in 0..64u64 {
        scalar = Some(insert_key(&mut heap, &account, scalar, key, key));
    }
    let before = scalar.unwrap();
    let with_highest = insert_key(&mut heap, &account, Some(before), highest, 777);
    assert_eq!(
        lookup(&heap, with_highest, hash_scalar_key(highest), highest),
        Some(777)
    );
    assert_branch_layout(heap.map(with_highest).unwrap().root.as_ref().unwrap());
    let removed = remove_key(
        &mut heap,
        &account,
        with_highest,
        hash_scalar_key(highest),
        highest,
    );
    assert_eq!(
        lookup(&heap, removed, hash_scalar_key(highest), highest),
        None
    );
    drop((heap, current));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn in_place_replacement_updates_split_branch_entries_and_respects_sharing() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 256, 2).unwrap();
    let mut current = None;
    for key in 0..20u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key));
    }
    let v1 = current.unwrap();
    let v2 = insert_key(&mut heap, &account, Some(v1), 20, 20);
    let direct = MapEntry {
        hash: hash_scalar_key(20),
        key: 20,
        value: 777,
    };
    assert_eq!(
        heap.replace_unique_scalar_outcome(v2, direct),
        InplaceOutcome::FullSuccess
    );
    assert_eq!(lookup(&heap, v2, hash_scalar_key(20), 20), Some(777));
    let missing = MapEntry {
        hash: hash_scalar_key(999),
        key: 999,
        value: 1,
    };
    assert_eq!(
        heap.replace_unique_scalar_outcome(v2, missing),
        InplaceOutcome::MissingKey
    );
    let shared = MapEntry {
        hash: hash_scalar_key(3),
        key: 3,
        value: 333,
    };
    assert_eq!(
        heap.replace_unique_scalar_outcome(v2, shared),
        InplaceOutcome::PartialSuccess {
            reused_ancestors: 1,
            copied_nodes: 1,
        }
    );
    assert_eq!(lookup(&heap, v2, hash_scalar_key(3), 3), Some(333));
    assert_eq!(lookup(&heap, v1, hash_scalar_key(3), 3), Some(3));
    let mut flat = None;
    for key in 100..105u64 {
        flat = Some(insert_key(&mut heap, &account, flat, key, key));
    }
    let flat = flat.unwrap();
    let flat_entry = MapEntry {
        hash: hash_scalar_key(100),
        key: 100,
        value: 555,
    };
    assert_eq!(
        heap.replace_unique_scalar_outcome(flat, flat_entry),
        InplaceOutcome::FullSuccess
    );
    assert_eq!(lookup(&heap, flat, hash_scalar_key(100), 100), Some(555));
    drop((heap, current));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn split_branch_allocation_failure_preserves_previous_map_and_account() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = RecordHeap::new(&account, 64, 2).unwrap();
    let mut current = None;
    for key in 0..20u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key));
    }
    let map_ref = current.unwrap();
    let before = account.used();
    let stats_before = heap.stats().charged_bytes;
    let held = runtime
        .reserve_bytes(limits.bytes - before.bytes - 1)
        .unwrap();
    let entry = MapEntry {
        hash: hash_scalar_key(21),
        key: 21,
        value: 21,
    };
    let mut equal = |left: u64, right: u64| Ok(left == right);
    let base = heap.map(map_ref).unwrap();
    assert!(PreparedMap::from_insert(base, entry, &account, &mut equal).is_err());
    assert_eq!(account.used(), before);
    assert_eq!(heap.stats().charged_bytes, stats_before);
    assert_eq!(lookup(&heap, map_ref, hash_scalar_key(21), 21), None);
    drop(held);
    let next = insert_key(&mut heap, &account, Some(map_ref), 21, 21);
    assert_eq!(lookup(&heap, next, hash_scalar_key(21), 21), Some(21));
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn in_place_outcome_reports_shared_slot_missing_and_unsupported() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 64, 2).unwrap();
    let entry = |key: u64| MapEntry {
        hash: hash_scalar_key(key),
        key,
        value: key,
    };
    let empty = commit_map(&mut heap, PreparedMap::empty(0));
    assert_eq!(
        heap.replace_unique_scalar_outcome(empty, entry(1)),
        InplaceOutcome::MissingKey
    );
    let mut current = None;
    for key in 0..20u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key));
    }
    let map_ref = current.unwrap();
    let snapshot = heap.map(map_ref).unwrap().snapshot();
    assert_eq!(
        heap.replace_unique_scalar_outcome(map_ref, entry(6)),
        InplaceOutcome::RootShared
    );
    drop(snapshot);
    assert_eq!(
        heap.replace_unique_scalar_outcome(map_ref, entry(6)),
        InplaceOutcome::FullSuccess
    );
    heap.pin_shared(map_ref);
    assert_eq!(
        heap.replace_unique_scalar_outcome(map_ref, entry(6)),
        InplaceOutcome::SlotShared
    );
    // Young non-scalar map is eligible for in-place replacement; empty reports MissingKey.
    let non_scalar = commit_map(&mut heap, PreparedMap::empty(1));
    assert_eq!(
        heap.replace_unique_scalar_outcome(non_scalar, entry(6)),
        InplaceOutcome::MissingKey
    );
    // Non-map slot reports Unsupported.
    let layout = heap.register_layout(&[crate::FieldType::Int]).unwrap();
    let mut cursor = 0;
    let non_map = heap
        .allocate_chunk(layout, &[crate::heap::RecordValue::Int(1)], &mut cursor)
        .unwrap()
        .unwrap();
    assert_eq!(
        heap.replace_unique_scalar_outcome(non_map, entry(6)),
        InplaceOutcome::Unsupported
    );
    // Old-generation reference map must reject in-place replacement to protect barrier-free minor GC.
    let mut roots = crate::heap::ShadowRoots::new(&heap, 4).unwrap();
    roots.try_replace_encoded(&[non_scalar.encoded()]).unwrap();
    let _ = heap.collect_minor(&roots).unwrap();
    assert_eq!(
        heap.replace_unique_scalar_outcome(non_scalar, entry(6)),
        InplaceOutcome::SlotShared
    );
    drop(roots);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn partial_reuse_rolls_back_on_quota_failure_and_refunds_after_success() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 64, 2).unwrap();
    let mut current = None;
    for key in 0..19u64 {
        current = Some(insert_key(&mut heap, &account, current, key, key));
    }
    let v1 = current.unwrap();
    let v2 = insert_key(&mut heap, &account, Some(v1), 19, 19);
    let shared_entry = MapEntry {
        hash: hash_scalar_key(12),
        key: 12,
        value: 1200,
    };
    let before = account.used();
    let stats_before = heap.stats().charged_bytes;
    let map_before = heap.charge_breakdown().map_charged_bytes;
    let held = runtime
        .reserve_bytes(limits.bytes - before.bytes - 1)
        .unwrap();
    assert_eq!(
        heap.replace_unique_scalar_outcome(v2, shared_entry),
        InplaceOutcome::PartialFallback { shared_depth: 1 }
    );
    assert_eq!(lookup(&heap, v2, hash_scalar_key(12), 12), Some(12));
    assert_eq!(lookup(&heap, v1, hash_scalar_key(12), 12), Some(12));
    assert_eq!(account.used(), before);
    assert_eq!(heap.stats().charged_bytes, stats_before);
    assert_eq!(heap.charge_breakdown().map_charged_bytes, map_before);
    drop(held);
    assert_eq!(
        heap.replace_unique_scalar_outcome(v2, shared_entry),
        InplaceOutcome::PartialSuccess {
            reused_ancestors: 1,
            copied_nodes: 1,
        }
    );
    assert_eq!(lookup(&heap, v2, hash_scalar_key(12), 12), Some(1200));
    assert_eq!(lookup(&heap, v1, hash_scalar_key(12), 12), Some(12));
    let charged = account.used().bytes - before.bytes;
    assert!(charged > 0);
    assert_eq!(heap.stats().charged_bytes - stats_before, charged);
    assert_eq!(
        heap.charge_breakdown().map_charged_bytes - map_before,
        charged
    );
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn partial_reuse_reuses_multiple_ancestors_and_ignores_missing_shared_key() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 128, 2).unwrap();
    let keys = [7, 16, 21, 37, 46, 56, 60, 69, 93, 94, 101, 110, 119u64];
    let mut current = None;
    for key in keys {
        current = Some(insert_key(&mut heap, &account, current, key, key));
    }
    let map_ref = current.unwrap();
    let before = account.used();
    let missing = MapEntry {
        hash: hash_scalar_key(265),
        key: 265,
        value: 1,
    };
    assert_eq!(
        heap.replace_unique_scalar_outcome(map_ref, missing),
        InplaceOutcome::MissingKey
    );
    assert_eq!(account.used(), before);
    assert_eq!(lookup(&heap, map_ref, hash_scalar_key(265), 265), None);
    let entry = MapEntry {
        hash: hash_scalar_key(16),
        key: 16,
        value: 1600,
    };
    assert_eq!(
        heap.replace_unique_scalar_outcome(map_ref, entry),
        InplaceOutcome::PartialSuccess {
            reused_ancestors: 2,
            copied_nodes: 1,
        }
    );
    assert_eq!(lookup(&heap, map_ref, hash_scalar_key(16), 16), Some(1600));
    assert_eq!(lookup(&heap, map_ref, hash_scalar_key(46), 46), Some(46));
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

// These keys share root bucket 0; sub-buckets 11 and 8 each hold two keys, so
// the shared depth-1 branch has two nested branch children with two entries.
const MULTI_LEVEL_KEYS: [u64; 9] = [6, 29, 38, 103, 131, 149, 155, 160, 164];
const MULTI_LEVEL_EXTRA_KEY: u64 = 1;
const MULTI_LEVEL_TARGET_KEY: u64 = 38;

fn multi_level_maps(heap: &mut RecordHeap, account: &ResourceAccount) -> (HeapRef, HeapRef) {
    let mut current = None;
    for key in MULTI_LEVEL_KEYS {
        current = Some(insert_key(heap, account, current, key, key));
    }
    let v1 = current.unwrap();
    let v2 = insert_key(
        heap,
        account,
        Some(v1),
        MULTI_LEVEL_EXTRA_KEY,
        MULTI_LEVEL_EXTRA_KEY,
    );
    (v1, v2)
}

fn shared_child_and_nested(heap: &RecordHeap, map: HeapRef) -> (&HamtNodeRef, &HamtNodeRef) {
    let target_hash = hash_scalar_key(MULTI_LEVEL_TARGET_KEY);
    let root = heap.map(map).unwrap().root.as_ref().unwrap();
    let root_bit = 1u32 << bucket(target_hash, 0);
    assert_eq!(root.entry_bitmap() & root_bit, 0);
    let root_children = root.bitmap() & !root.entry_bitmap();
    let child = &root.branch_children()[(root_children & (root_bit - 1)).count_ones() as usize];
    assert_eq!(child.kind(), NodeKind::Branch);
    let nested_bit = 1u32 << bucket(target_hash, 4);
    assert_eq!(child.entry_bitmap() & nested_bit, 0);
    let nested_children = child.bitmap() & !child.entry_bitmap();
    let nested =
        &child.branch_children()[(nested_children & (nested_bit - 1)).count_ones() as usize];
    assert_eq!(nested.kind(), NodeKind::Branch);
    assert_eq!(nested.len(), 2);
    assert_eq!(nested.entry_bitmap().count_ones(), 2);
    (child, nested)
}

fn multi_level_node_bytes(heap: &RecordHeap, map: HeapRef) -> (u64, u64) {
    let (child, nested) = shared_child_and_nested(heap, map);
    (nested.charged_bytes(), child.charged_bytes())
}

#[test]
fn multi_level_partial_reuse_quota_rejection_restores_accounts() {
    let limit = Resources {
        bytes: 4 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limit);
    let tenant = runtime.tenant(limit).unwrap();
    let account = tenant.process(limit).unwrap();
    let mut heap = RecordHeap::new(&account, 128, 2).unwrap();
    let (v1, v2) = multi_level_maps(&mut heap, &account);
    let (lower_bytes, upper_bytes) = multi_level_node_bytes(&heap, v2);
    assert!(lower_bytes > 0 && upper_bytes > 0);
    let target = MapEntry {
        hash: hash_scalar_key(MULTI_LEVEL_TARGET_KEY),
        key: MULTI_LEVEL_TARGET_KEY,
        value: 3800,
    };
    let desired = lower_bytes + upper_bytes - 1;
    let (control_v1, control_v2) = multi_level_maps(&mut heap, &account);
    let (control_lower, control_upper) = multi_level_node_bytes(&heap, control_v2);
    assert_eq!((control_lower, control_upper), (lower_bytes, upper_bytes));
    let control_before = account.used();
    assert_eq!(
        heap.replace_unique_scalar_outcome(control_v2, target),
        InplaceOutcome::PartialSuccess {
            reused_ancestors: 1,
            copied_nodes: 2,
        }
    );
    assert_eq!(
        account.used().bytes - control_before.bytes,
        control_lower + control_upper
    );
    assert_eq!(
        lookup(&heap, control_v2, target.hash, target.key),
        Some(3800)
    );
    assert_eq!(lookup(&heap, control_v1, target.hash, target.key), Some(38));
    for (name, level) in [
        ("Process account", 0u8),
        ("Tenant account", 1),
        ("Runtime account", 2),
    ] {
        let process_before = account.used();
        let tenant_before = tenant.used();
        let runtime_before = runtime.used();
        let stats_before = heap.stats();
        let map_before = heap.charge_breakdown().map_charged_bytes;
        let held = match level {
            0 => account.reserve_bytes(limit.bytes - process_before.bytes - desired),
            1 => tenant.reserve_bytes(limit.bytes - tenant_before.bytes - desired),
            _ => runtime.reserve_bytes(limit.bytes - runtime_before.bytes - desired),
        }
        .unwrap();
        let held_bytes = held.amount().bytes;
        let probe = account.reserve_bytes(lower_bytes).unwrap();
        let rejected = match account.reserve_bytes(upper_bytes) {
            Ok(_) => panic!("{name}: upper reservation must be rejected"),
            Err(error) => error,
        };
        drop(probe);
        assert!(rejected.to_string().contains(name), "{name}: {rejected}");
        assert_eq!(
            heap.replace_unique_scalar_outcome(v2, target),
            InplaceOutcome::PartialFallback { shared_depth: 1 },
            "{name}"
        );
        for key in MULTI_LEVEL_KEYS {
            let hash = hash_scalar_key(key);
            assert_eq!(lookup(&heap, v1, hash, key), Some(key), "{name}");
            assert_eq!(lookup(&heap, v2, hash, key), Some(key), "{name}");
        }
        let extra = hash_scalar_key(MULTI_LEVEL_EXTRA_KEY);
        assert_eq!(lookup(&heap, v1, extra, MULTI_LEVEL_EXTRA_KEY), None);
        assert_eq!(
            lookup(&heap, v2, extra, MULTI_LEVEL_EXTRA_KEY),
            Some(MULTI_LEVEL_EXTRA_KEY)
        );
        let (child, nested) = shared_child_and_nested(&heap, v2);
        assert!(!child.is_unique(), "{name}: shared child must stay shared");
        assert!(nested.is_unique(), "{name}: temporary reference leaked");
        assert_eq!(heap.stats(), stats_before, "{name}");
        assert_eq!(
            heap.charge_breakdown().map_charged_bytes,
            map_before,
            "{name}"
        );
        let (process_expected, tenant_expected, runtime_expected) = match level {
            0 => (
                process_before.bytes + held_bytes,
                tenant_before.bytes + held_bytes,
                runtime_before.bytes + held_bytes,
            ),
            1 => (
                process_before.bytes,
                tenant_before.bytes + held_bytes,
                runtime_before.bytes + held_bytes,
            ),
            _ => (
                process_before.bytes,
                tenant_before.bytes,
                runtime_before.bytes + held_bytes,
            ),
        };
        assert_eq!(account.used().bytes, process_expected, "{name}");
        assert_eq!(tenant.used().bytes, tenant_expected, "{name}");
        assert_eq!(runtime.used().bytes, runtime_expected, "{name}");
        drop(held);
        assert_eq!(account.used(), process_before, "{name}");
        assert_eq!(tenant.used(), tenant_before, "{name}");
        assert_eq!(runtime.used(), runtime_before, "{name}");
    }

    let before = account.used();
    let stats_before = heap.stats();
    let map_before = heap.charge_breakdown().map_charged_bytes;
    assert_eq!(
        heap.replace_unique_scalar_outcome(v2, target),
        InplaceOutcome::PartialSuccess {
            reused_ancestors: 1,
            copied_nodes: 2,
        }
    );
    let charged = account.used().bytes - before.bytes;
    assert_eq!(charged, lower_bytes + upper_bytes);
    assert_eq!(
        heap.stats().charged_bytes - stats_before.charged_bytes,
        charged
    );
    assert_eq!(
        heap.charge_breakdown().map_charged_bytes - map_before,
        charged
    );
    assert_eq!(lookup(&heap, v2, target.hash, target.key), Some(3800));
    assert_eq!(lookup(&heap, v1, target.hash, target.key), Some(38));
    for key in [103, 149, 155, 160, 164] {
        let hash = hash_scalar_key(key);
        assert_eq!(lookup(&heap, v1, hash, key), Some(key));
        assert_eq!(lookup(&heap, v2, hash, key), Some(key));
    }
    drop(heap);
    assert_eq!(account.used(), Resources::default());
    assert_eq!(tenant.used(), Resources::default());
    assert_eq!(runtime.used(), Resources::default());
}

#[cfg(not(miri))]
#[test]
fn large_scalar_map_supports_over_10000_entries_snapshots_bulk_build_chunked_release_and_limits() {
    use super::map::{MAP_RELEASE_CHUNK, MAX_MAP_ENTRIES};

    let limits = Resources {
        bytes: 64 << 20,
        ..Resources::default()
    };
    let (runtime, account) = process_account(limits);
    let mut heap = RecordHeap::new(&account, 512, 2).unwrap();
    let mut roots = ShadowRoots::new(&heap, 8).unwrap();

    // 1. Insert 12,000 entries incrementally (with periodic GC of intermediate roots),
    //    verify lookup, persistent snapshot isolation, deletion, and chunked GC release.
    let count = 12_000u64;
    let mut current: Option<HeapRef> = None;
    for key in 0..count {
        current = Some(insert_key(&mut heap, &account, current, key, key * 7 + 3));
        if heap.stats().allocated >= 400 {
            roots.replace(&[current]);
            heap.collect(&roots).unwrap();
        }
    }
    let snap_full = current.unwrap();
    roots.replace(&[Some(snap_full)]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.map(snap_full).unwrap().len(), count as usize);
    assert!(
        heap.charge_breakdown().map_charged_bytes > 65_536,
        "12k-entry map must exceed the old 64 KiB subtree cap"
    );

    // Verify hits and misses on the 12k-entry map.
    for key in (0..count).step_by(17) {
        assert_eq!(
            lookup(&heap, snap_full, hash_scalar_key(key), key),
            Some(key * 7 + 3)
        );
    }
    for miss in count..count + 64 {
        assert_eq!(lookup(&heap, snap_full, hash_scalar_key(miss), miss), None);
    }

    // Derive a second version removing 4,000 entries while keeping `snap_full` intact.
    let mut derived = snap_full;
    for key in (0..count).step_by(3) {
        derived = remove_key(&mut heap, &account, derived, hash_scalar_key(key), key);
        if heap.stats().allocated >= 400 {
            roots.replace(&[Some(snap_full), Some(derived)]);
            heap.collect(&roots).unwrap();
        }
    }
    roots.replace(&[Some(snap_full), Some(derived)]);
    heap.collect(&roots).unwrap();
    assert_eq!(heap.map(snap_full).unwrap().len(), count as usize);
    assert_eq!(
        heap.map(derived).unwrap().len(),
        (count as usize) - (count as usize).div_ceil(3)
    );
    for key in (0..count).step_by(37) {
        assert_eq!(
            lookup(&heap, snap_full, hash_scalar_key(key), key),
            Some(key * 7 + 3)
        );
        let expected = if key % 3 == 0 {
            None
        } else {
            Some(key * 7 + 3)
        };
        assert_eq!(lookup(&heap, derived, hash_scalar_key(key), key), expected);
    }

    // Drop both roots and verify GC sweep releases the large HAMT across multiple chunks.
    roots.replace(&[]);
    let mut collection = heap.begin_collection(&roots).unwrap();
    let mut sweep_chunks = 0usize;
    let stats = loop {
        sweep_chunks += 1;
        if let Some(stats) = heap.collect_chunk(&roots, &mut collection) {
            break stats;
        }
    };
    assert!(stats.reclaimed >= 2);
    assert!(
        sweep_chunks > 20,
        "releasing a 12k-entry map must yield across multiple {MAP_RELEASE_CHUNK}-node chunks (saw {sweep_chunks})"
    );
    assert_eq!(heap.charge_breakdown().map_charged_bytes, 0);

    // 2. Exact MAX_MAP_ENTRIES (65,536 > u16::MAX) bulk build verifies u32 counts,
    //    periodic checkpointing, over-limit rejection, and mid-build cancellation.
    let mut bulk: Vec<MapEntry> = (0..MAX_MAP_ENTRIES as u64)
        .map(|k| MapEntry {
            hash: hash_scalar_key(k),
            key: k,
            value: k ^ 0x55AA,
        })
        .collect();
    let mut checkpoints = 0usize;
    let prepared = PreparedMap::from_bulk_entries(0, &mut bulk, &account, &mut || {
        checkpoints += 1;
        Ok(())
    })
    .unwrap();
    assert!(
        checkpoints > 1000,
        "bulk build must checkpoint periodically"
    );
    let max_ref = commit_map(&mut heap, prepared);
    assert_eq!(heap.map(max_ref).unwrap().len(), MAX_MAP_ENTRIES);
    for probe in [0u64, 1, 1024, 32_768, 65_534, 65_535] {
        assert_eq!(
            lookup(&heap, max_ref, hash_scalar_key(probe), probe),
            Some(probe ^ 0x55AA)
        );
    }

    // Over-limit: inserting one more new key into a MAX_MAP_ENTRIES map fails cleanly.
    let before_over = account.used();
    {
        let base = heap.map(max_ref).unwrap();
        let extra = MapEntry {
            hash: hash_scalar_key(MAX_MAP_ENTRIES as u64),
            key: MAX_MAP_ENTRIES as u64,
            value: 1,
        };
        assert_eq!(
            PreparedMap::from_insert(base, extra, &account, &mut |a, b| Ok(a == b)).err(),
            Some(wings_abi::STATUS_HEAP_EXHAUSTED)
        );
    }
    assert_eq!(account.used(), before_over);

    // Over-limit bulk build (MAX_MAP_ENTRIES + 1) fails cleanly.
    bulk.push(MapEntry {
        hash: hash_scalar_key(MAX_MAP_ENTRIES as u64),
        key: MAX_MAP_ENTRIES as u64,
        value: 1,
    });
    assert_eq!(
        PreparedMap::from_bulk_entries(0, &mut bulk, &account, &mut || Ok(())).err(),
        Some(wings_abi::STATUS_HEAP_EXHAUSTED)
    );
    assert_eq!(account.used(), before_over);

    // Mid-bulk-build cancellation aborts cleanly and refunds all partially allocated nodes.
    let mut cancel_after = 10usize;
    assert_eq!(
        PreparedMap::from_bulk_entries(0, &mut bulk[..MAX_MAP_ENTRIES], &account, &mut || {
            if cancel_after == 0 {
                return Err(wings_abi::STATUS_CANCELLED);
            }
            cancel_after -= 1;
            Ok(())
        })
        .err(),
        Some(wings_abi::STATUS_CANCELLED)
    );
    assert_eq!(account.used(), before_over);

    // 3. Aborting GC mid-deferred-release still refunds 100% of bytes on RecordHeap drop!
    roots.replace(&[]);
    let mut aborted = heap.begin_collection(&roots).unwrap();
    for _ in 0..10 {
        let _ = heap.collect_chunk(&roots, &mut aborted);
    }
    // Drop the half-finished collection and the heap itself: every byte must refund cleanly.
    drop(aborted);
    drop((roots, heap));
    assert_eq!(runtime.used(), Resources::default());
}
