use super::torture::{POISON_FIELD, POISON_LAYOUT};
use super::*;

fn test_process_account() -> ResourceAccount {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 4,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant_accounted(limits).unwrap();
    tenant.process_accounted(limits).unwrap()
}

#[test]
fn sweep_and_reclaim_poison_dead_slots_and_pass_consistency_audit() {
    let _guard = GcTortureGuard::new(1);
    let process = test_process_account();
    let mut heap = RecordHeap::new(&process, 16, 4).unwrap();
    let mut roots = ShadowRoots::new(&heap, 8).unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let pair = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();

    let kept_child = heap.allocate(leaf, &[RecordValue::Int(11)]).unwrap();
    let kept_parent = heap
        .allocate(pair, &[RecordValue::Int(22), RecordValue::Ref(kept_child)])
        .unwrap();
    let dead_a = heap.allocate(leaf, &[RecordValue::Int(33)]).unwrap();
    let dead_b = heap.allocate(leaf, &[RecordValue::Int(44)]).unwrap();

    roots.replace(&[Some(kept_parent)]);
    heap.audit_consistency(&roots).unwrap();

    let minor = heap.collect_minor(&roots).unwrap();
    assert_eq!(minor.reclaimed, 2);
    for dead in [dead_a, dead_b] {
        let slot = &heap.slots[dead.slot as usize];
        assert!(!slot.occupied);
        assert_eq!(slot.layout, POISON_LAYOUT);
        assert_eq!(slot.inline_fields, [POISON_FIELD; INLINE_RECORD_FIELDS]);
    }
    heap.audit_consistency(&roots).unwrap();

    // Major GC also poisons newly dead old-generation slots.
    roots.replace(&[]);
    let major = heap.collect(&roots).unwrap();
    assert_eq!(major.reclaimed, 2);
    for dead in [kept_child, kept_parent] {
        let slot = &heap.slots[dead.slot as usize];
        assert!(!slot.occupied);
        assert_eq!(slot.layout, POISON_LAYOUT);
        assert_eq!(slot.inline_fields, [POISON_FIELD; INLINE_RECORD_FIELDS]);
    }
    heap.audit_consistency(&roots).unwrap();

    // Reallocating into poisoned slots cleanly overwrites metadata and fields.
    let reused = heap.allocate(leaf, &[RecordValue::Int(77)]).unwrap();
    roots.replace(&[Some(reused)]);
    assert_eq!(heap.get(reused, 0).unwrap(), RecordValue::Int(77));
    heap.audit_consistency(&roots).unwrap();
}

#[test]
fn reclaim_slot_to_spares_clears_nursery_old_bit_for_minor_gc_soundness() {
    let _guard = GcTortureGuard::new(1);
    let process = test_process_account();
    let mut heap = RecordHeap::new(&process, 8, 4).unwrap();
    let mut roots = ShadowRoots::new(&heap, 8).unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let pair = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();

    // Promote `old_leaf` (slot 0) to the old generation.
    let old_leaf = heap.allocate(leaf, &[RecordValue::Int(1)]).unwrap();
    roots.replace(&[Some(old_leaf)]);
    let stats = heap.collect_minor(&roots).unwrap();
    assert_eq!(stats.retained, 1);
    assert!(
        heap.nursery
            .is_old(heap.slots.len(), old_leaf.slot as usize)
    );

    // Allocate a second leaf (slot 1) and recycle `old_leaf` via `try_recycle_sole_leaf`.
    // Previously `reclaim_slot_to_spares` forgot to clear `nursery.old_bits[0]`,
    // leaving slot 0 marked old while unoccupied!
    let next_leaf = heap.allocate(leaf, &[RecordValue::Int(2)]).unwrap();
    heap.try_recycle_sole_leaf(old_leaf, next_leaf);
    roots.replace(&[Some(next_leaf)]);
    assert!(
        !heap
            .nursery
            .is_old(heap.slots.len(), old_leaf.slot as usize),
        "reclaimed slot must not retain old-gen bit"
    );
    assert_eq!(heap.slots[old_leaf.slot as usize].layout, POISON_LAYOUT);
    heap.audit_consistency(&roots).unwrap();

    // Now allocate a young child (slot 0) and a young parent holding it, or
    // vice-versa so the recycled slot holds a `Ref` to a genuinely young child.
    let young_child = heap.allocate(leaf, &[RecordValue::Int(99)]).unwrap();
    let young_parent = heap
        .allocate(pair, &[RecordValue::Int(55), RecordValue::Ref(young_child)])
        .unwrap();
    // Force `young_parent` to be allocated in the recycled slot (slot 0) in a
    // second cycle: keep only `next_leaf`, promote it, recycle it, then allocate
    // child first (slot 2) and parent into recycled slot (slot 1).
    roots.replace(&[Some(next_leaf), Some(young_parent)]);
    heap.audit_consistency(&roots).unwrap();
    let minor = heap.collect_minor(&roots).unwrap();
    assert_eq!(minor.reclaimed, 0);
    assert_eq!(heap.get(young_child, 0).unwrap(), RecordValue::Int(99));
    heap.audit_consistency(&roots).unwrap();

    // Explicitly exercise `sweep_except_sole_leaf` reclaiming an old slot, then
    // reusing that exact slot for a parent pointing to a brand-new young child.
    let keep = heap.allocate(leaf, &[RecordValue::Int(5)]).unwrap();
    let old_slot_idx = young_parent.slot as usize;
    assert!(heap.nursery.is_old(heap.slots.len(), old_slot_idx));
    heap.sweep_except_sole_leaf(keep);
    assert!(!heap.nursery.is_old(heap.slots.len(), old_slot_idx));
    roots.replace(&[Some(keep)]);
    heap.audit_consistency(&roots).unwrap();

    let filler = heap.allocate(leaf, &[RecordValue::Int(10)]).unwrap();
    let child = heap.allocate(leaf, &[RecordValue::Int(1234)]).unwrap();
    // Free `filler` via minor GC so the parent gets placed at the lowest slot,
    // ensuring we test a recycled old slot pointing to a fresh young child.
    roots.replace(&[Some(keep), Some(child)]);
    let _ = heap.collect_minor(&roots).unwrap();
    let _ = filler;
    let fresh_young_child = heap.allocate(leaf, &[RecordValue::Int(4321)]).unwrap();
    let parent_in_reclaimed = heap
        .allocate(
            pair,
            &[RecordValue::Int(88), RecordValue::Ref(fresh_young_child)],
        )
        .unwrap();
    roots.replace(&[Some(parent_in_reclaimed)]);
    heap.audit_consistency(&roots).unwrap();
    let _ = heap.collect_minor(&roots).unwrap();
    assert_eq!(
        heap.get(fresh_young_child, 0).unwrap(),
        RecordValue::Int(4321)
    );
    heap.audit_consistency(&roots).unwrap();
}

#[test]
fn audit_consistency_detects_corrupted_heap_invariants() {
    let process = test_process_account();
    let mut heap = RecordHeap::new(&process, 8, 4).unwrap();
    let mut roots = ShadowRoots::new(&heap, 8).unwrap();
    let leaf = heap.register_layout(&[FieldType::Int]).unwrap();
    let pair = heap
        .register_layout(&[FieldType::Int, FieldType::Ref])
        .unwrap();

    let child = heap.allocate(leaf, &[RecordValue::Int(7)]).unwrap();
    let parent = heap
        .allocate(pair, &[RecordValue::Int(8), RecordValue::Ref(child)])
        .unwrap();
    roots.replace(&[Some(parent)]);
    heap.audit_consistency(&roots).unwrap();

    // 1. Old-generation slot pointing to a young-generation child.
    let cap = heap.slots.len();
    heap.nursery
        .promote_word(cap, parent.slot as usize >> 6, 1u64 << (parent.slot & 63));
    let err = heap.audit_consistency(&roots).unwrap_err();
    assert!(
        err.contains("references young slot"),
        "unexpected error: {err}"
    );
    heap.nursery
        .clear_old(cap, parent.slot as usize >> 6, (parent.slot & 63) as usize);

    // 2. Unoccupied slot marked old in nursery.
    heap.nursery.promote_word(cap, 0, 1u64 << 7);
    let err = heap.audit_consistency(&roots).unwrap_err();
    assert!(err.contains("still marked old"), "unexpected error: {err}");
    heap.nursery.clear_old(cap, 0, 7);

    // 3. Occupied slot carrying POISON_LAYOUT.
    let saved_layout = heap.slots[child.slot as usize].layout;
    heap.slots[child.slot as usize].layout = POISON_LAYOUT;
    let err = heap.audit_consistency(&roots).unwrap_err();
    assert!(err.contains("POISON_LAYOUT"), "unexpected error: {err}");
    heap.slots[child.slot as usize].layout = saved_layout;

    // 4. Dangling record reference field.
    let saved_field = heap.slots[parent.slot as usize].inline_fields[1];
    heap.slots[parent.slot as usize].inline_fields[1] = POISON_FIELD;
    let err = heap.audit_consistency(&roots).unwrap_err();
    assert!(err.contains("dangling ref"), "unexpected error: {err}");
    heap.slots[parent.slot as usize].inline_fields[1] = saved_field;

    // 5. Desynchronized allocated counter.
    heap.allocated += 1;
    let err = heap.audit_consistency(&roots).unwrap_err();
    assert!(
        err.contains("allocated counter mismatch"),
        "unexpected error: {err}"
    );
    heap.allocated -= 1;

    // Restored heap passes audit again.
    heap.audit_consistency(&roots).unwrap();
}
