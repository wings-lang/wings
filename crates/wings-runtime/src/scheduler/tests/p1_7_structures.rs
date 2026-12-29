use super::*;
use crate::scheduler::sup_tree::SupTree;

#[test]
fn sup_tree_dynamic_children_swap_remove_tracks_indices_and_cleans_up() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 64,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let proc_acc = tenant.process_accounted(limits).unwrap();

    let mut sup_tree = SupTree::new();
    let sup_a = SchedulerPid {
        scheduler: 1,
        slot: 0,
        generation: 1,
    };
    let sup_b = SchedulerPid {
        scheduler: 1,
        slot: 1,
        generation: 1,
    };
    let spec = wings_abi::SupervisorSpec {
        strategy: wings_abi::SupervisorStrategy::OneForOne,
        max_restarts: 2,
        within_ms: 5000,
        children: Vec::new(),
        dynamic: Some(wings_abi::DynamicChildSpec {
            actor: "Worker".into(),
            restart: wings_abi::ChildRestart::Transient,
            max_children: 128,
        }),
    };
    sup_tree.insert_supervisor(sup_a, SupTree::build_node(&proc_acc, &spec).unwrap());
    sup_tree.insert_supervisor(sup_b, SupTree::build_node(&proc_acc, &spec).unwrap());

    let children: Vec<SchedulerPid> = (10..110u32)
        .map(|slot| SchedulerPid {
            scheduler: 1,
            slot,
            generation: 1,
        })
        .collect();
    for (idx, &child) in children.iter().enumerate() {
        sup_tree
            .attach_dynamic_child(sup_a, child, idx as i64 + 1)
            .unwrap();
    }
    assert_eq!(sup_tree.dynamic_count(sup_a), Some(100));

    // Wrong supervisor cannot detach another supervisor's child or corrupt its index.
    assert!(!sup_tree.detach_dynamic_child(sup_b, children[0]));
    assert_eq!(sup_tree.dynamic_count(sup_a), Some(100));

    // Detach front, middle, and back elements to exercise swap_remove index updates.
    assert!(sup_tree.detach_dynamic_child(sup_a, children[0]));
    assert!(!sup_tree.detach_dynamic_child(sup_a, children[0]));
    assert!(sup_tree.detach_dynamic_child(sup_a, children[50]));
    assert!(sup_tree.detach_dynamic_child(sup_a, children[99]));
    assert_eq!(sup_tree.dynamic_count(sup_a), Some(97));

    // Retire elements swapped into slots 0 and 50 via on_actor_retire, verifying
    // transient failure accounting still tracks the parent and escalates after max_restarts.
    let now = Instant::now();
    let c1 = sup_tree.on_actor_retire(children[98], 1, false, now);
    assert!(c1.escalate_supervisors.is_empty());
    let c2 = sup_tree.on_actor_retire(children[97], 1, false, now);
    assert!(c2.escalate_supervisors.is_empty());
    let c3 = sup_tree.on_actor_retire(children[96], 1, false, now);
    assert_eq!(c3.escalate_supervisors, vec![sup_a]);
    assert_eq!(sup_tree.dynamic_count(sup_a), Some(94));

    // Retiring the supervisor drains all remaining 94 dynamic children.
    let cleanup = sup_tree.on_actor_retire(sup_a, 1, false, now);
    assert_eq!(cleanup.children_to_stop.len(), 94);
    assert_eq!(sup_tree.dynamic_count(sup_a), None);

    drop((cleanup, sup_tree.drain_all(), proc_acc, tenant));
    assert_eq!(root.used(), Resources::default());
}

#[test]
fn monitor_arena_shrinks_after_peak_drain_and_reuses_cleanly() {
    let limits = Resources {
        bytes: 32 << 20,
        processes: 4,
        messages: 4096,
        requests: 16,
    };
    let root = ResourceAccount::runtime(limits);
    let tenant = root.tenant_accounted(limits).unwrap();
    let proc_acc = tenant.process_accounted(limits).unwrap();

    let mut arena = MonitorArena::new();
    let mut slots: super::lazy_table::LazyTable<Slot> =
        super::lazy_table::LazyTable::new(&tenant, 1024, || Slot {
            generation: 0,
            creating: false,
            actor: None,
        })
        .unwrap();

    let mut ids = Vec::with_capacity(512);
    for i in 0..512u32 {
        let owner = SchedulerPid {
            scheduler: 1,
            slot: i,
            generation: 1,
        };
        let target = SchedulerPid {
            scheduler: 1,
            slot: (i + 1) % 512,
            generation: 1,
        };
        let id = arena.alloc_id();
        let entry = Box::new(MonitorEntry {
            id,
            owner,
            target_capability: 1,
            handler_index: 0,
            fast_eligible: true,
            max_steps: 64,
            reason: None,
            envelope_charge: proc_acc
                .reserve_envelope(std::mem::size_of::<Envelope>() as u64)
                .unwrap(),
            _node_charge: proc_acc
                .reserve(Resources {
                    bytes: std::mem::size_of::<MonitorEntry>() as u64,
                    ..Resources::default()
                })
                .unwrap(),
            next: None,
        });
        arena.insert(&mut slots, entry, Some(target));
        ids.push((owner, id));
    }
    assert_eq!(arena.count(), 512);
    assert!(arena.debug_retained_bytes() > 32 * 1024);

    for (owner, id) in ids {
        assert!(arena.cancel(&mut slots, owner, id).is_some());
    }
    assert_eq!(arena.count(), 0);
    assert_eq!(arena.debug_retained_bytes(), 0);

    // Re-insert and trigger via on_actor_retire after shrinking to verify clean reuse.
    let owner = SchedulerPid {
        scheduler: 1,
        slot: 2,
        generation: 1,
    };
    let target = SchedulerPid {
        scheduler: 1,
        slot: 3,
        generation: 1,
    };
    let id = arena.alloc_id();
    let entry = Box::new(MonitorEntry {
        id,
        owner,
        target_capability: 9,
        handler_index: 0,
        fast_eligible: true,
        max_steps: 64,
        reason: None,
        envelope_charge: proc_acc
            .reserve_envelope(std::mem::size_of::<Envelope>() as u64)
            .unwrap(),
        _node_charge: proc_acc
            .reserve(Resources {
                bytes: std::mem::size_of::<MonitorEntry>() as u64,
                ..Resources::default()
            })
            .unwrap(),
        next: None,
    });
    arena.insert(&mut slots, entry, Some(target));
    assert_eq!(arena.count(), 1);
    let _ = arena.on_actor_retire(&mut slots, target, 7);
    assert_eq!(arena.pending_count(), 1);
    let cancelled = arena.cancel(&mut slots, owner, id).unwrap();
    assert_eq!(cancelled.reason, Some(7));
    drop(cancelled);
    assert_eq!(arena.count(), 0);
    assert_eq!(arena.pending_count(), 0);

    drop((arena, slots, proc_acc, tenant));
    assert_eq!(root.used(), Resources::default());
}
