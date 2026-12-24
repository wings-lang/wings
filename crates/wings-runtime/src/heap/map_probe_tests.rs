use super::map_probe::map_probe_stats;
use super::*;

#[test]
fn probe_counts_map_updates_and_node_allocations() {
    let limits = Resources {
        bytes: 1 << 22,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let account = runtime.tenant(limits).unwrap().process(limits).unwrap();
    let mut heap = RecordHeap::new(&account, 64, 2).unwrap();
    let before = map_probe_stats();
    let mut equal = |left: u64, right: u64| Ok(left == right);
    let empty = StoredMap::empty(0);
    let mut current: Option<HeapRef> = None;
    for key in 0..12u64 {
        let entry = map::MapEntry {
            hash: map::hash_scalar_key(key),
            key,
            value: key,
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
    let after = map_probe_stats();
    assert!(after.map_root_rebuild_count - before.map_root_rebuild_count >= 12);
    assert!(after.map_node_allocated_bytes - before.map_node_allocated_bytes > 0);
    assert!(after.map_root_allocated_bytes - before.map_root_allocated_bytes > 0);
    assert!(after.map_branch_entry_count - before.map_branch_entry_count > 0);
    assert!(after.map_branch_child_count - before.map_branch_child_count > 0);
    drop((heap, current));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn probe_counts_partial_success_and_fallback_outcomes() {
    use super::map_probe::record_inplace_outcome;
    let before = map_probe_stats();
    assert!(!record_inplace_outcome(InplaceOutcome::PartialFallback {
        shared_depth: 2,
    }));
    assert!(record_inplace_outcome(InplaceOutcome::PartialSuccess {
        reused_ancestors: 2,
        copied_nodes: 1,
    }));
    let after = map_probe_stats();
    assert!(
        after.map_inplace_partial_fallback_count - before.map_inplace_partial_fallback_count >= 1
    );
    assert!(
        after.map_inplace_partial_success_count - before.map_inplace_partial_success_count >= 1
    );
    assert!(
        after.map_inplace_reused_ancestor_count - before.map_inplace_reused_ancestor_count >= 2
    );
    assert!(after.map_inplace_copied_node_count - before.map_inplace_copied_node_count >= 1);
    assert!(after.map_inplace_success_count - before.map_inplace_success_count >= 1);
    assert!(after.map_inplace_child_shared_count - before.map_inplace_child_shared_count >= 2);
    assert!(after.map_inplace_shared_depth[2] - before.map_inplace_shared_depth[2] >= 2);
}
