use super::*;

#[test]
fn committed_root_is_independent_from_sixty_four_compiler_slots() {
    let (runtime, mut heap) = fixture(2);
    let committed = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(7)])
        .unwrap();
    let candidate = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(9)])
        .unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        committed.encoded() as i64,
    )
    .unwrap();
    let slots = [candidate.encoded(); MAX_SHADOW_ROOTS];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: slots.len(),
    };
    // SAFETY: `frame` and `slots` are live on this stack frame.
    unsafe { heap.collect(&frame) }.unwrap();
    assert_eq!(heap.stats().allocated, 2);
    let invalid_slots = [0];
    let invalid = ShadowFrame {
        previous: &frame,
        slots: invalid_slots.as_ptr(),
        count: 1,
    };
    let before = heap.stats();
    assert!(
        // SAFETY: `invalid` links to live `frame` and `invalid_slots`; zero handle fails validation.
        unsafe { heap.collect(&invalid) }.is_err()
    );
    assert_eq!(heap.stats(), before);
    assert_eq!(heap.heap.get(committed, 0).unwrap(), RecordValue::Int(7));
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        candidate.encoded() as i64,
    )
    .unwrap();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert!(heap.heap.get(committed, 0).is_err());
    assert!(
        heap.commit_typed(
            wings_abi::ValueType::RecordRef(0),
            committed.encoded() as i64
        )
        .is_err()
    );
    assert_eq!(heap.committed_ref(), Some(candidate));
    assert!(
        heap.commit_typed(wings_abi::ValueType::RecordRef(0), 0)
            .is_err()
    );
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.heap.get(candidate, 0).unwrap(), RecordValue::Int(9));
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn nested_compiler_frames_keep_only_explicit_references() {
    let (runtime, mut heap) = fixture(3);
    let first = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(11)])
        .unwrap();
    let second = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(22)])
        .unwrap();
    let dead = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(33)])
        .unwrap();
    let parent_slots = [first.encoded()];
    let parent = ShadowFrame {
        previous: std::ptr::null(),
        slots: parent_slots.as_ptr(),
        count: 1,
    };
    let child_slots = [second.encoded(), first.encoded()];
    let child = ShadowFrame {
        previous: &parent,
        slots: child_slots.as_ptr(),
        count: 2,
    };
    let charged = runtime.used();
    // SAFETY: `child` and `parent` frames and their slot arrays are live on this stack frame.
    unsafe { heap.collect(&child) }.unwrap();
    assert_eq!(heap.stats().allocated, 2);
    assert!(heap.heap.get(dead, 0).is_err());
    // SAFETY: `parent` and `parent_slots` are live on this stack frame.
    unsafe { heap.collect(&parent) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.heap.get(first, 0).unwrap(), RecordValue::Int(11));
    assert!(heap.heap.get(second, 0).is_err());
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().allocated, 0);
    // Root array growth is incremental; idle compaction refunds the retained
    // capacity, after which usage must match the pre-collection charge exactly.
    assert!(heap.roots.shrink_to_min());
    assert_eq!(runtime.used(), charged);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn invalid_roots_and_frame_limits_never_start_collection() {
    let (_, mut heap) = fixture(2);
    let live = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(1)])
        .unwrap();
    let slots = [live.encoded(), 0];
    let invalid_handle = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 2,
    };
    let null_slots = ShadowFrame {
        previous: std::ptr::null(),
        slots: std::ptr::null(),
        count: 1,
    };
    let oversized = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 65,
    };
    let mut cycle = ShadowFrame {
        previous: std::ptr::null(),
        slots: std::ptr::null(),
        count: 0,
    };
    let cycle_ptr = std::ptr::from_mut(&mut cycle);
    // SAFETY: `cycle_ptr` points to local `cycle`; writing through the raw pointer keeps the self-link valid.
    unsafe { (*cycle_ptr).previous = cycle_ptr.cast_const() };
    for frame in [
        std::ptr::from_ref(&invalid_handle),
        std::ptr::from_ref(&null_slots),
        std::ptr::from_ref(&oversized),
        cycle_ptr.cast_const(),
    ] {
        let before = heap.stats();
        assert!(
            // SAFETY: Each `frame` points to an initialized local `ShadowFrame`; malformed metadata fails validation.
            unsafe { heap.collect(frame) }.is_err()
        );
        assert_eq!(heap.stats(), before);
        assert_eq!(heap.heap.get(live, 0).unwrap(), RecordValue::Int(1));
    }
    let slots = [live.encoded(); 64];
    let parent = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 64,
    };
    let child = ShadowFrame {
        previous: &parent,
        slots: slots.as_ptr(),
        count: 1,
    };
    let before = heap.stats();
    assert!(
        // SAFETY: `child` links to live `parent` and `slots`; total count 65 exceeds root limit.
        unsafe { heap.collect(&child) }.is_err()
    );
    assert_eq!(heap.stats(), before);
    // SAFETY: `parent` and `slots` are live on this stack frame.
    unsafe { heap.collect(&parent) }.unwrap();
    assert_eq!(heap.stats().allocated, 1);
}

#[test]
fn stale_roots_fail_before_reclaiming_valid_objects() {
    let (_, mut heap) = fixture(1);
    let stale = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(1)])
        .unwrap();
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    let current = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(2)])
        .unwrap();
    let slots = [stale.encoded()];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: slots.as_ptr(),
        count: 1,
    };
    let before = heap.stats();
    assert!(
        // SAFETY: `frame` and `slots` are live on stack; stale generation handle fails validation.
        unsafe { heap.collect(&frame) }.is_err()
    );
    assert_eq!(heap.stats(), before);
    assert_eq!(heap.heap.get(current, 0).unwrap(), RecordValue::Int(2));
}

#[test]
fn cold_actor_hibernation_sweeps_burst_garbage_and_shrinks_elastic_heap() {
    let (runtime, mut heap) = fixture(64);
    let base_cap = heap.stats().capacity;
    let base_bytes = heap.stats().charged_bytes;
    assert_eq!(base_cap, 2);

    // Commit a single live record, then allocate 20 dead burst temporaries so
    // the elastic heap expands from 8 -> 32 slots.
    let live = heap
        .heap
        .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(42)])
        .unwrap();
    heap.commit_typed(wings_abi::ValueType::RecordRef(0), live.encoded() as i64)
        .unwrap();
    for value in 0..20i64 {
        let _ = heap
            .heap
            .allocate(heap.named_layout(0).unwrap(), &[RecordValue::Int(value)])
            .unwrap();
    }
    assert_eq!(heap.stats().capacity, 32);
    assert!(heap.stats().charged_bytes > base_bytes);
    assert!(heap.heap.needs_hibernation());

    // Automatic idle hibernation collects dead burst temporaries and shrinks
    // back to the 8-slot minimum capacity, refunding all excess bytes.
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().capacity, base_cap);
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.stats().charged_bytes, base_bytes);
    assert!(!heap.heap.needs_hibernation());
    assert_eq!(heap.heap.get(live, 0).unwrap(), RecordValue::Int(42));

    // A second idle hibernation call is a no-op (zero extra collections).
    let collections_after = heap.stats().collections;
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().collections, collections_after);

    // Explicit hibernate on an already-compact actor with no spare buffers returns Ok(false).
    assert!(!heap.hibernate().unwrap());

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn idle_compaction_releases_caches_and_lazy_worklist_without_gc() {
    let limits = Resources {
        bytes: 4 << 20,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new(&process, 64).unwrap();
    assert!(!heap.heap.has_worklist());
    assert!(heap.cold.as_deref().is_none_or(|c| c.byte_undos.is_none()));

    // Populate transient incoming, byte_undos, and expanded shadow roots without growing slots.
    let before_transient = runtime.used().bytes;
    let _ = heap.ensure_incoming().unwrap();
    assert_eq!(
        runtime.used().bytes,
        before_transient
            + std::mem::size_of::<AotHeapCold>() as u64
            + std::mem::size_of::<[u64; 64]>() as u64
    );
    let live_ref = heap
        .heap
        .allocate(heap.heap.layout_for_index(0), &[RecordValue::Unit])
        .unwrap();
    heap.record_byte_undo(live_ref, 0, 1, [1, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(
        runtime.used().bytes,
        before_transient
            + std::mem::size_of::<AotHeapCold>() as u64
            + std::mem::size_of::<[u64; 64]>() as u64
            + std::mem::size_of::<[ByteUndo; MAX_BYTE_UNDOS]>() as u64
    );
    heap.commit_byte_undos();
    let expanded_roots = [live_ref.encoded(); 12];
    heap.roots.try_replace_encoded(&expanded_roots).unwrap();
    heap.roots.replace(&[]);
    assert!(heap.roots.is_expanded());
    assert!(heap.cold.as_deref().is_some_and(|c| c.byte_undos.is_some()));

    // Idle compaction drops all transient buffers in O(1) without triggering a GC cycle.
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().collections, 0);
    assert!(heap.cold.as_deref().is_none_or(|c| c.incoming.is_none()));
    assert!(heap.cold.as_deref().is_none_or(|c| c.byte_undos.is_none()));
    assert!(!heap.roots.is_expanded());
    assert_eq!(runtime.used().bytes, before_transient);

    // Small heaps (<= 64 slots) trace on stack; >64 slots lazily allocate & release worklist.
    heap.roots.replace(&[Some(live_ref)]);
    heap.heap.collect(&heap.roots).unwrap();
    heap.roots.replace(&[]);
    assert!(!heap.heap.has_worklist());
    let mut big_heap = AotHeap::new(&process, 128).unwrap();
    let unit = big_heap.heap.layout_for_index(0);
    let mut big_ref = live_ref;
    for _ in 0..70 {
        big_ref = big_heap.heap.allocate(unit, &[RecordValue::Unit]).unwrap();
    }
    big_heap.roots.replace(&[Some(big_ref)]);
    big_heap.heap.collect(&big_heap.roots).unwrap();
    big_heap.roots.replace(&[]);
    assert!(big_heap.heap.has_worklist());
    big_heap.hibernate_if_expanded();
    assert!(!big_heap.heap.has_worklist());
    drop((big_heap, heap));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn aot_heap_wraps_exhausted_slot_generations_without_retiring_slots_or_blocking_shrink() {
    let (runtime, mut heap) = fixture(64);
    let base_cap = heap.stats().capacity;
    let layout = heap.named_layout(0).unwrap();

    // 1. GC sweep wraps u32::MAX -> 1 without retiring the slot.
    heap.heap.set_slot_generation(0, u32::MAX);
    let max_gen_ref = heap.heap.allocate(layout, &[RecordValue::Int(11)]).unwrap();
    assert_eq!(max_gen_ref.encoded(), (u64::from(u32::MAX) << 32));
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.stats().retired, 0);
    assert_eq!(heap.stats().allocated, 0);
    assert!(heap.heap.import_reference(max_gen_ref.encoded()).is_err());

    let wrapped_ref = heap.heap.allocate(layout, &[RecordValue::Int(22)]).unwrap();
    assert_eq!(wrapped_ref.encoded(), 1u64 << 32);
    assert_eq!(heap.heap.get(wrapped_ref, 0).unwrap(), RecordValue::Int(22));

    // 2. Sole-leaf commit recycling wraps u32::MAX -> 1 without retiring the slot.
    heap.heap.set_slot_generation(0, u32::MAX);
    let old_state = heap
        .heap
        .import_reference(u64::from(u32::MAX) << 32)
        .unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        old_state.encoded() as i64,
    )
    .unwrap();
    let new_state = heap.heap.allocate(layout, &[RecordValue::Int(33)]).unwrap();
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        new_state.encoded() as i64,
    )
    .unwrap();
    assert_eq!(heap.stats().retired, 0);
    assert_eq!(heap.stats().allocated, 1);
    assert!(heap.heap.import_reference(old_state.encoded()).is_err());

    let reused = heap.heap.allocate(layout, &[RecordValue::Int(44)]).unwrap();
    assert_eq!(reused.encoded(), 1u64 << 32);

    // 3. Expanded upper slots at u32::MAX wrap cleanly during hibernation and still shrink.
    for value in 0..20i64 {
        let temp = heap
            .heap
            .allocate(layout, &[RecordValue::Int(value)])
            .unwrap();
        let slot_idx = (temp.encoded() & 0xffff_ffff) as usize;
        if slot_idx >= base_cap {
            heap.heap.set_slot_generation(slot_idx, u32::MAX);
        }
    }
    assert!(heap.stats().capacity > base_cap);
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().retired, 0);
    assert_eq!(heap.stats().capacity, base_cap);
    assert_eq!(heap.stats().allocated, 1);

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn aot_heap_purges_cached_empty_list_and_dead_byte_undos_across_generation_wrap() {
    let (runtime, mut heap) = fixture(8);
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);

    // Populate cached_empty_list in slot 0 at generation 1.
    let mut empty_out = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with live `flag` and writable `empty_out`.
        unsafe { heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut empty_out) },
        STATUS_OK
    );
    assert_eq!(empty_out, 1u64 << 32);
    assert!(heap.cached_empty_list_ref().is_some());

    // Simulate slot 0 wrapping back from u32::MAX -> 1 on GC sweep, then occupy slot 0
    // with a named record at generation 1.
    heap.heap.set_slot_generation(0, u32::MAX);
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert!(heap.cached_empty_list_ref().is_none());

    let layout = heap.named_layout(0).unwrap();
    let record_in_slot0 = heap.heap.allocate(layout, &[RecordValue::Int(99)]).unwrap();
    assert_eq!(record_in_slot0.encoded(), 1u64 << 32);
    heap.commit_typed(
        wings_abi::ValueType::RecordRef(0),
        record_in_slot0.encoded() as i64,
    )
    .unwrap();

    // Syncing context and requesting HEAP_EMPTY_INTS must not alias slot 0's record.
    let mut ctx = context(&mut heap, &flag);
    heap.sync_to_context(&mut ctx);
    assert_eq!(ctx.heap_empty_list, 0);
    rebind_heap(&mut ctx, &mut heap);
    let mut fresh_empty = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is freshly bound to `heap` with writable `fresh_empty`.
        unsafe { heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut fresh_empty) },
        STATUS_OK
    );
    assert_ne!(fresh_empty, record_in_slot0.encoded());

    // Dead byte_undo at slot 1 generation 1 is purged on GC and cannot corrupt a new buffer
    // allocated in the same slot after wrapping u32::MAX -> 1.
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    let dead_buf = raw_bytes(&mut heap, b"old!");
    let dead_slot = (dead_buf & 0xffff_ffff) as usize;
    assert_eq!(dead_slot, 1);
    let dead_ref = heap.heap.import_reference(dead_buf).unwrap();
    assert_eq!(
        heap.heap
            .try_replace_bytes_in_place(dead_ref, 0, 1, b'X' as u64),
        Some([b'o', 0, 0, 0, 0, 0, 0, 0])
    );
    heap.record_byte_undo(dead_ref, 0, 1, [b'o', 0, 0, 0, 0, 0, 0, 0]);
    heap.heap.set_slot_generation(dead_slot, u32::MAX);
    // SAFETY: Null root pointer signals an empty shadow-frame chain.
    unsafe { heap.collect(std::ptr::null()) }.unwrap();
    assert_eq!(heap.byte_undo_len(), 0);

    let fresh_buf = raw_bytes(&mut heap, b"new!");
    assert_eq!((fresh_buf & 0xffff_ffff) as usize, dead_slot);
    assert_eq!(fresh_buf >> 32, 1);
    heap.rollback_byte_undos();
    let fresh_ref = heap.heap.import_reference(fresh_buf).unwrap();
    assert_eq!(heap.heap.bytes(fresh_ref).unwrap(), b"new!");

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn full_gc_defers_active_shrink_until_low_utilization_persists_and_idle_still_shrinks() {
    let (runtime, mut heap) = fixture(64);
    let layout = heap.named_layout(0).unwrap();
    let live = heap.heap.allocate(layout, &[RecordValue::Int(42)]).unwrap();
    heap.commit_typed(wings_abi::ValueType::RecordRef(0), live.encoded() as i64)
        .unwrap();
    for value in 0..60i64 {
        heap.heap
            .allocate(layout, &[RecordValue::Int(value)])
            .unwrap();
    }
    assert_eq!(heap.stats().capacity, 64);

    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);
    let mut output = 0u64;
    // The first two full GCs after growth reuse capacity; the third shrinks.
    for _ in 0..2 {
        rebind_heap(&mut ctx, &mut heap);
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap` with live `flag` and writable `output`.
            unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut output) },
            STATUS_OK
        );
        assert_eq!(heap.stats().allocated, 1);
        assert_eq!(heap.stats().capacity, 64);
    }
    rebind_heap(&mut ctx, &mut heap);
    assert_eq!(
        // SAFETY: `ctx` is freshly bound to `heap` with live `flag` and writable `output`.
        unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut output) },
        STATUS_OK
    );
    assert_eq!(heap.stats().capacity, 32);

    // Idle hibernation still reclaims aggressively despite the active lag.
    heap.hibernate_if_expanded();
    assert_eq!(heap.stats().capacity, 2);
    assert_eq!(heap.stats().allocated, 1);
    assert_eq!(heap.heap.get(live, 0).unwrap(), RecordValue::Int(42));

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn allocation_retry_distinguishes_minor_escalation_major_fallback_and_exhaustion() {
    use wings_abi::{HEAP_FILL_BYTES, HEAP_RECORD_NEW};
    // 1. Long-lived old state + dead young objects: record allocation triggers
    //    only Minor GC and succeeds without running a Major GC.
    {
        let (runtime, mut heap) = fixture(8);
        let layout = heap.named_layout(0).unwrap();
        let old_live = heap.heap.allocate(layout, &[RecordValue::Int(1)]).unwrap();
        let old_dead = heap.heap.allocate(layout, &[RecordValue::Int(2)]).unwrap();
        // Promote both into old generation by collecting with both rooted.
        let both = [old_live.encoded(), old_dead.encoded()];
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut ctx = context(&mut heap, &flag);
        ctx.slow_path = Some(resume_one_step);
        ctx.slice_remaining = 4096;
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: both.as_ptr(),
            count: both.len(),
        };
        ctx.roots = &frame;
        let mut out = 0u64;
        assert_eq!(
            // SAFETY: `ctx` is bound to `heap` with live `frame` rooting both records and writable `out`.
            unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut out) },
            STATUS_OK
        );
        assert!(!heap.heap.has_young());

        // Commit only `old_live` (so `old_dead` is unreachable old-gen) and fill
        // remaining 6 slots with dead young records.
        heap.commit_typed(
            wings_abi::ValueType::RecordRef(0),
            old_live.encoded() as i64,
        )
        .unwrap();
        for i in 0..6i64 {
            heap.heap
                .allocate(layout, &[RecordValue::Int(100 + i)])
                .unwrap();
        }
        assert_eq!(heap.stats().allocated, 8);
        assert!(heap.heap.has_young());
        let minor_before = heap.heap.minor_collections();
        let total_before = heap.stats().collections;

        let mut ctx = context(&mut heap, &flag);
        ctx.slow_path = Some(resume_one_step);
        ctx.slice_remaining = 4096;
        let args = [0u64, 999u64];
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap`; `args` matches `Box` schema and `out` is writable.
            unsafe {
                heap_call(
                    &mut ctx,
                    HEAP_RECORD_NEW,
                    args.as_ptr() as usize as u64,
                    &mut out,
                )
            },
            STATUS_OK
        );
        // Only Minor ran (not Major): old_dead is still occupied, young garbage gone.
        assert_eq!(heap.heap.minor_collections(), minor_before + 1);
        assert_eq!(heap.stats().collections, total_before + 1);
        assert_eq!(heap.stats().allocated, 3); // old_live + old_dead + newly allocated
        assert_eq!(heap.heap.get(old_dead, 0).unwrap(), RecordValue::Int(2));

        // 2. Now promote everything (no young objects left) and fill all slots
        //    with old objects where `old_dead` is unreachable: next full-heap
        //    allocation skips Minor completely and runs Major directly.
        let mut tmp_roots = vec![old_live.encoded()];
        for i in 0..5i64 {
            let r = heap
                .heap
                .allocate(layout, &[RecordValue::Int(200 + i)])
                .unwrap();
            tmp_roots.push(r.encoded());
        }
        let mut ctx = context(&mut heap, &flag);
        ctx.slow_path = Some(resume_one_step);
        ctx.slice_remaining = 4096;
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: tmp_roots.as_ptr(),
            count: tmp_roots.len(),
        };
        ctx.roots = &frame;
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap` with live `frame` rooting `tmp_roots`.
            unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut out) },
            STATUS_OK
        );
        // Re-fill the 2 freed slots and promote them too so all 8 are old-gen.
        let r1 = heap
            .heap
            .allocate(layout, &[RecordValue::Int(301)])
            .unwrap();
        let r2 = heap
            .heap
            .allocate(layout, &[RecordValue::Int(302)])
            .unwrap();
        tmp_roots.push(r1.encoded());
        tmp_roots.push(r2.encoded());
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: tmp_roots.as_ptr(),
            count: tmp_roots.len(),
        };
        ctx.roots = &frame;
        rebind_heap(&mut ctx, &mut heap);
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap` with `frame` pointing to updated `tmp_roots`.
            unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut out) },
            STATUS_OK
        );
        ctx.roots = std::ptr::null();
        assert_eq!(heap.stats().allocated, 8);
        assert!(!heap.heap.has_young());

        let minor_before = heap.heap.minor_collections();
        let total_before = heap.stats().collections;
        let args = [0u64, 777u64];
        rebind_heap(&mut ctx, &mut heap);
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap`; `args` matches `Box` schema and `out` is writable.
            unsafe {
                heap_call(
                    &mut ctx,
                    HEAP_RECORD_NEW,
                    args.as_ptr() as usize as u64,
                    &mut out,
                )
            },
            STATUS_OK
        );
        assert_eq!(heap.heap.minor_collections(), minor_before);
        assert_eq!(heap.stats().collections, total_before + 1);
        assert_eq!(heap.stats().allocated, 2); // old_live + new

        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }

    // 3. Minor reclaims a tiny young object (insufficient bytes for a 4 KiB
    //    buffer) while a dead old-gen 4 KiB buffer exists: acquire_managed_buffer
    //    must escalate to Major GC and succeed rather than falsely exhausting.
    {
        let limits = Resources {
            bytes: 32 * 1024,
            processes: 4,
            messages: 32,
            requests: 8,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant(limits).unwrap();
        let process = tenant.process(limits).unwrap();
        let mut heap = AotHeap::new(&process, 16).unwrap();
        let flag = std::sync::atomic::AtomicU32::new(0);
        let mut out = 0u64;

        // Allocate an 8 KiB buffer and promote it into old generation, then unroot it.
        let big_len = 8 * 1024u64;
        let mut ctx = context(&mut heap, &flag);
        ctx.slow_path = Some(resume_one_step);
        ctx.slice_remaining = 4096;
        let fill_args = [big_len, b'a' as u64, 0];
        assert_eq!(
            // SAFETY: `ctx` is bound to `heap`; `fill_args` holds 3 words and `out` is writable.
            unsafe {
                heap_call(
                    &mut ctx,
                    HEAP_FILL_BYTES,
                    fill_args.as_ptr() as usize as u64,
                    &mut out,
                )
            },
            STATUS_OK
        );
        let old_big = out;
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: &old_big,
            count: 1,
        };
        ctx.roots = &frame;
        assert_eq!(
            // SAFETY: `ctx` is bound to `heap` with live `frame` rooting `old_big`.
            unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut out) },
            STATUS_OK
        );
        ctx.roots = std::ptr::null();
        assert!(!heap.heap.has_young());

        // Compute remaining headroom and allocate a dead young 64-byte buffer,
        // then request a buffer that only fits if the 8 KiB old-gen buffer is reclaimed.
        let tiny_args = [64u64, b'b' as u64, 0];
        rebind_heap(&mut ctx, &mut heap);
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap`; `tiny_args` holds 3 words and `out` is writable.
            unsafe {
                heap_call(
                    &mut ctx,
                    HEAP_FILL_BYTES,
                    tiny_args.as_ptr() as usize as u64,
                    &mut out,
                )
            },
            STATUS_OK
        );
        assert!(heap.heap.has_young());
        let avail = limits.bytes - runtime.used().bytes;
        // Request more than `avail + 64` (so Minor reclaiming 64B is NOT enough),
        // but less than `avail + 64 + 8192` (so Major reclaiming old_big succeeds).
        let need = avail + 4096;
        assert!(need < avail + big_len);

        let minor_before = heap.heap.minor_collections();
        let total_before = heap.stats().collections;
        let need_args = [need, b'c' as u64, 0];
        rebind_heap(&mut ctx, &mut heap);
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap`; `need_args` holds 3 words and `out` is writable.
            unsafe {
                heap_call(
                    &mut ctx,
                    HEAP_FILL_BYTES,
                    need_args.as_ptr() as usize as u64,
                    &mut out,
                )
            },
            STATUS_OK
        );
        assert_eq!(heap.heap.minor_collections(), minor_before + 1);
        assert_eq!(heap.stats().collections, total_before + 2); // 1 minor + 1 major

        // 4. Genuine exhaustion: keep the new big buffer rooted and request another
        //    equally large buffer -> returns STATUS_HEAP_EXHAUSTED cleanly.
        let live_big = out;
        let frame = ShadowFrame {
            previous: std::ptr::null(),
            slots: &live_big,
            count: 1,
        };
        ctx.roots = &frame;
        rebind_heap(&mut ctx, &mut heap);
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap` with live `frame` rooting `live_big`.
            unsafe {
                heap_call(
                    &mut ctx,
                    HEAP_FILL_BYTES,
                    need_args.as_ptr() as usize as u64,
                    &mut out,
                )
            },
            STATUS_HEAP_EXHAUSTED
        );
        drop(heap);
        assert_eq!(runtime.used(), Resources::default());
    }
}

#[test]
fn chunked_minor_gc_observes_cancellation_and_preserves_explicit_major_collect() {
    use wings_abi::HEAP_RECORD_NEW;
    let (runtime, mut heap) = fixture(64);
    let layout = heap.named_layout(0).unwrap();
    for i in 0..64i64 {
        heap.heap.allocate(layout, &[RecordValue::Int(i)]).unwrap();
    }
    // Pre-set cancellation flag before allocation triggers chunked Minor GC.
    let cancelled = std::sync::atomic::AtomicU32::new(wings_abi::CONTROL_CANCELLED);
    let mut ctx = context(&mut heap, &cancelled);
    let mut out = 0u64;
    let args = [0u64, 1u64];
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with live `cancelled` flag; `args` matches `Box` schema.
        unsafe {
            heap_call(
                &mut ctx,
                HEAP_RECORD_NEW,
                args.as_ptr() as usize as u64,
                &mut out,
            )
        },
        wings_abi::STATUS_CANCELLED
    );
    // Explicit HEAP_COLLECT with clean flag still runs Major GC even with young slots.
    let clean = std::sync::atomic::AtomicU32::new(0);
    let minor_before = heap.heap.minor_collections();
    let mut ctx = context(&mut heap, &clean);
    ctx.slow_path = Some(resume_one_step);
    ctx.slice_remaining = 4096;
    assert_eq!(
        // SAFETY: `ctx` is freshly bound to `heap` with live `clean` flag and writable `out`.
        unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut out) },
        STATUS_OK
    );
    assert_eq!(heap.heap.minor_collections(), minor_before);
    assert_eq!(heap.stats().allocated, 0);

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn major_gc_with_multiple_roots_does_not_expand_root_table_under_tight_byte_quota() {
    use wings_abi::HEAP_FILL_BYTES;

    // Keep `heap.roots` unexpanded (inline capacity = 1), root multiple live
    // objects, promote an unreachable old-gen buffer, and tighten the byte
    // quota so expanding `ShadowRoots` (which would need >= 16 bytes for cap 2
    // or 32 bytes for cap 4) would fail. Major GC must still reclaim the dead
    // old-gen buffer, succeed in allocating, preserve all rooted values, and
    // still report exhaustion once everything is live.
    let limits = Resources {
        bytes: 32 * 1024,
        processes: 4,
        messages: 32,
        requests: 8,
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let process = tenant.process(limits).unwrap();
    let records = [wings_abi::RecordSchema {
        name: "Box".into(),
        fields: vec![("value".into(), wings_abi::ValueType::Int)],
    }];
    let mut heap = AotHeap::new_with_records(&process, 16, &records).unwrap();
    let layout = heap.named_layout(0).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut out = 0u64;

    // Create 3 live records that will stay rooted across Major GC.
    let r1 = heap.heap.allocate(layout, &[RecordValue::Int(11)]).unwrap();
    let r2 = heap.heap.allocate(layout, &[RecordValue::Int(22)]).unwrap();
    let r3 = heap.heap.allocate(layout, &[RecordValue::Int(33)]).unwrap();

    // Allocate a 4 KiB buffer, promote all 4 objects to old generation, then
    // unroot the 4 KiB buffer so only old-gen garbage remains.
    let mut ctx = context(&mut heap, &flag);
    ctx.slow_path = Some(resume_one_step);
    ctx.slice_remaining = 4096;
    let old_buf_len = 4096u64;
    let fill_args = [old_buf_len, b'x' as u64, 0];
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap`; `fill_args` holds 3 words and `out` is writable.
        unsafe {
            heap_call(
                &mut ctx,
                HEAP_FILL_BYTES,
                fill_args.as_ptr() as usize as u64,
                &mut out,
            )
        },
        STATUS_OK
    );
    let old_dead_buf = out;
    let promote_roots = [r1.encoded(), r2.encoded(), r3.encoded(), old_dead_buf];
    let promote_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: promote_roots.as_ptr(),
        count: promote_roots.len(),
    };
    ctx.roots = &promote_frame;
    rebind_heap(&mut ctx, &mut heap);
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with live `promote_frame` and writable `out`.
        unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut out) },
        STATUS_OK
    );
    assert!(!heap.heap.has_young());
    assert!(!heap.roots.is_expanded());

    // Consume almost all remaining byte headroom with an external reservation
    // so fewer than 16 bytes remain (insufficient to expand `ShadowRoots` from
    // inline capacity 1 to capacity 4 = 32 bytes).
    let headroom = limits.bytes - runtime.used().bytes;
    assert!(headroom >= 32);
    let pin = process.reserve_bytes(headroom - 8).unwrap();
    assert_eq!(limits.bytes - runtime.used().bytes, 8);

    // Keep the 3 records rooted while requesting a 2 KiB buffer: Minor GC is
    // skipped (no young objects), Major GC must run without growing
    // `heap.roots`, reclaim the 4 KiB dead old-gen buffer, and satisfy the
    // 2 KiB allocation.
    let live_roots = [r1.encoded(), r2.encoded(), r3.encoded()];
    let live_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: live_roots.as_ptr(),
        count: live_roots.len(),
    };
    ctx.roots = &live_frame;
    let alloc_args = [2048u64, b'y' as u64, 0];
    rebind_heap(&mut ctx, &mut heap);
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with live `live_frame`; `alloc_args` holds 3 words.
        unsafe {
            heap_call(
                &mut ctx,
                HEAP_FILL_BYTES,
                alloc_args.as_ptr() as usize as u64,
                &mut out,
            )
        },
        STATUS_OK
    );
    assert!(!heap.roots.is_expanded());
    assert_eq!(heap.heap.get(r1, 0).unwrap(), RecordValue::Int(11));
    assert_eq!(heap.heap.get(r2, 0).unwrap(), RecordValue::Int(22));
    assert_eq!(heap.heap.get(r3, 0).unwrap(), RecordValue::Int(33));

    // Genuine exhaustion: keep the newly allocated 2 KiB buffer rooted too and
    // request 4 KiB (more than the ~2 KiB headroom left) -> STATUS_HEAP_EXHAUSTED.
    let all_live = [r1.encoded(), r2.encoded(), r3.encoded(), out];
    let all_live_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: all_live.as_ptr(),
        count: all_live.len(),
    };
    ctx.roots = &all_live_frame;
    let oom_args = [4096u64, b'z' as u64, 0];
    rebind_heap(&mut ctx, &mut heap);
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with live `all_live_frame`; `oom_args` holds 3 words.
        unsafe {
            heap_call(
                &mut ctx,
                HEAP_FILL_BYTES,
                oom_args.as_ptr() as usize as u64,
                &mut out,
            )
        },
        STATUS_HEAP_EXHAUSTED
    );
    assert!(!heap.roots.is_expanded());
    assert_eq!(heap.heap.get(r1, 0).unwrap(), RecordValue::Int(11));
    assert_eq!(heap.heap.get(r2, 0).unwrap(), RecordValue::Int(22));
    assert_eq!(heap.heap.get(r3, 0).unwrap(), RecordValue::Int(33));

    drop(pin);
    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}
