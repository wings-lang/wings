use super::*;

// Frame slots/count are read through raw pointers during GC, so incremental
// writes only look unused to static analysis.
#[allow(unused_assignments)]
#[test]
fn string_metadata_preserves_char_len_across_shared_transfers_and_o1_fast_paths() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let s_acc = tenant.process(limits).unwrap();
    let r_acc = tenant.process(limits).unwrap();
    let mut sender = AotHeap::new(&s_acc, 8).unwrap();
    let mut receiver = AotHeap::new(&r_acc, 8).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut s_ctx = context(&mut sender, &flag);
    s_ctx.slow_path = Some(resume_one_step);
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);

    // Multi-byte UTF-8 >= SHARED_BYTES_THRESHOLD promotes to Shared(Arc<[u8]>) on export.
    let emoji = "😀".repeat(256); // 1024 bytes, 256 Unicode scalar values
    // SAFETY: `s_ctx` is bound to `sender` with null roots; `emoji` bytes stay live for the call.
    let (status, s_str) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [emoji.as_ptr() as usize as i64, emoji.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let s_roots = [s_str];
    let s_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: s_roots.as_ptr(),
        count: 1,
    };
    s_ctx.roots = &s_frame;
    s_ctx.slow_path = Some(collect_on_resume);
    let mut args = [s_str as i64];
    // SAFETY: `s_ctx` is bound to `sender` with `s_str` rooted in `s_frame`.
    let payload = unsafe { export_buffers(&mut s_ctx, &mut args, 0, 1) }.unwrap();
    assert!(payload.shared.is_some());

    // Sender's promoted slot still reports exact O(1) char_len (256) with 0 budget steps.
    s_ctx.remaining_steps = 0;
    assert_eq!(
        // SAFETY: `s_ctx` is bound to `sender` with `s_str` rooted in `s_frame`.
        unsafe { bytes(&mut s_ctx, wings_abi::HEAP_STRING_LEN, [s_str as i64, 0, 0]) },
        (STATUS_OK, 256)
    );

    // Receiver imports shared Arc<[u8]> and also reports O(1) char_len = 256.
    // SAFETY: `r_ctx` is bound to `receiver` with null roots; `payload` matches `args`.
    unsafe { import_arguments(&mut r_ctx, &mut args, &ListPayload::default(), &payload) }.unwrap();
    let r_str = args[0] as u64;
    // Root the imported string immediately: with the small initial heap capacity,
    // literal allocation below can trigger GC and would otherwise free it.
    let mut r_roots = [r_str, 0, 0, 0];
    let mut r_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: r_roots.as_ptr(),
        count: 1,
    };
    r_ctx.roots = &r_frame;
    r_ctx.slow_path = Some(collect_on_resume);
    r_ctx.remaining_steps = 0;
    assert_eq!(
        // SAFETY: `r_ctx` is bound to `receiver` with `r_str` rooted in `r_frame`.
        unsafe { bytes(&mut r_ctx, wings_abi::HEAP_STRING_LEN, [r_str as i64, 0, 0]) },
        (STATUS_OK, 256)
    );

    // Metadata fast-rejects same-byte-length / different-char-length ("é" vs "ab") in 1 step,
    // and distinguishes same-lead-byte UTF-8 ("é" vs "à") accurately.
    r_ctx.remaining_steps = 4096;
    // SAFETY: `r_ctx` is bound to `receiver` with valid `r_frame`; static literal `"é"` has 2 bytes.
    let (_, e_acute) = unsafe {
        bytes(
            &mut r_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            ["é".as_ptr() as usize as i64, 2, 0],
        )
    };
    r_roots[1] = e_acute;
    r_frame.slots = r_roots.as_ptr();
    r_frame.count = 2;
    r_ctx.roots = &r_frame;
    // SAFETY: `r_ctx` is bound to `receiver` with freshly rebound `r_frame`; `"ab"` has 2 bytes.
    let (_, ab) = unsafe {
        bytes(
            &mut r_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            ["ab".as_ptr() as usize as i64, 2, 0],
        )
    };
    r_roots[2] = ab;
    r_frame.slots = r_roots.as_ptr();
    r_frame.count = 3;
    r_ctx.roots = &r_frame;
    // SAFETY: `r_ctx` is bound to `receiver` with freshly rebound `r_frame`; `"à"` has 2 bytes.
    let (_, a_grave) = unsafe {
        bytes(
            &mut r_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            ["à".as_ptr() as usize as i64, 2, 0],
        )
    };
    r_roots[3] = a_grave;
    r_frame.slots = r_roots.as_ptr();
    r_frame.count = 4;
    r_ctx.roots = &r_frame;
    r_ctx.remaining_steps = 1;
    assert_eq!(
        // SAFETY: `r_ctx` is bound to `receiver` with all 4 handles rooted in `r_frame`.
        unsafe {
            bytes(
                &mut r_ctx,
                wings_abi::HEAP_EQUAL_STRINGS,
                [e_acute as i64, ab as i64, 0],
            )
        },
        (STATUS_OK, 0)
    );
    r_ctx.remaining_steps = 4;
    assert_eq!(
        // SAFETY: `r_ctx` is bound to `receiver` with all 4 handles rooted in `r_frame`.
        unsafe {
            bytes(
                &mut r_ctx,
                wings_abi::HEAP_EQUAL_STRINGS,
                [e_acute as i64, a_grave as i64, 0],
            )
        },
        (STATUS_OK, 0)
    );

    drop((payload, sender, receiver, s_acc, r_acc, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn single_field_inline_strings_carry_char_len_while_multi_field_payloads_do_not() {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let s_acc = tenant.process(limits).unwrap();
    let r_acc = tenant.process(limits).unwrap();
    let mut sender = AotHeap::new(&s_acc, 8).unwrap();
    let mut receiver = AotHeap::new(&r_acc, 8).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut s_ctx = context(&mut sender, &flag);
    s_ctx.slow_path = Some(resume_one_step);
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);

    // 40 bytes / 14 scalar values — well under SHARED_BYTES_THRESHOLD, so the
    // payload stays inline (`Owned` on the reply path).
    let text = "中😀".repeat(7);
    // SAFETY: `s_ctx` is bound to `sender` with null roots; `text` bytes stay live for the call.
    let (status, small) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [text.as_ptr() as usize as i64, text.len() as i64, 0],
        )
    };
    assert_eq!(status, STATUS_OK);
    let roots = [small];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: roots.as_ptr(),
        count: 1,
    };
    s_ctx.roots = &frame;
    s_ctx.slow_path = Some(collect_on_resume);

    let mut single = [small as i64];
    // SAFETY: `s_ctx` is bound to `sender` with `small` rooted in `frame`.
    let payload = unsafe { export_buffers(&mut s_ctx, &mut single, 0, 1) }.unwrap();
    assert!(payload.shared.is_none() && payload.shared_segments.is_none());
    assert_eq!(payload.char_len, Some(14));
    assert_eq!(payload.inline_char_len(0), Some(14));
    // SAFETY: `r_ctx` is bound to `receiver` with null roots; `payload` matches `single`.
    unsafe { import_arguments(&mut r_ctx, &mut single, &ListPayload::default(), &payload) }
        .unwrap();
    let imported = single[0] as u64;
    r_ctx.remaining_steps = 0;
    assert_eq!(
        // SAFETY: `r_ctx` is bound to `receiver` and `imported` is rooted in `receiver`'s incoming slots.
        unsafe {
            bytes(
                &mut r_ctx,
                wings_abi::HEAP_STRING_LEN,
                [imported as i64, 0, 0],
            )
        },
        (STATUS_OK, 14)
    );
    r_ctx.remaining_steps = 4096;
    drop(payload);

    // Two fields spread across one payload: the single count cannot describe
    // both, so no field inherits a cached inline length — but the bytes and
    // lengths still roundtrip exactly.
    let mut pair = [small as i64, small as i64];
    // SAFETY: `s_ctx` is bound to `sender` with `small` rooted in `frame`.
    let multi = unsafe { export_buffers(&mut s_ctx, &mut pair, 0, 3) }.unwrap();
    assert_eq!(multi.char_len, None);
    assert_eq!(multi.inline_char_len(0), None);
    assert_eq!(multi.inline_char_len(1), None);
    // SAFETY: `r_ctx` is bound to `receiver` with null roots; `multi` matches `pair`.
    unsafe { import_arguments(&mut r_ctx, &mut pair, &ListPayload::default(), &multi) }.unwrap();
    for slot in pair {
        let reference = receiver.heap.import_reference(slot as u64).unwrap();
        assert_eq!(
            receiver.heap.string_bytes(reference).unwrap(),
            text.as_bytes()
        );
    }
    receiver.clear_incoming();
    drop((multi, sender, receiver, s_acc, r_acc, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn slot_unique_flag_tracks_inline_records_cons_cells_commits_children_and_gc() {
    let schemas = [wings_abi::RecordSchema {
        name: "Pair".into(),
        fields: vec![
            ("a".into(), wings_abi::ValueType::Int),
            ("b".into(), wings_abi::ValueType::ListRef(0)),
        ],
    }];
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let acc = tenant.process(limits).unwrap();
    let shared = SharedAotLayouts::build(wings_abi::SchemaSet::new(
        &schemas,
        &[wings_abi::ValueType::Int],
        &[],
    ))
    .unwrap();
    let mut heap = AotHeap::new_with_shared_layouts(&acc, 8, &shared).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);

    // EmptyInts is shared/cached -> unique == 0.
    let mut empty = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with null roots and writable `empty` slot.
        unsafe { heap_call(&mut ctx, HEAP_EMPTY_INTS, 0, &mut empty) },
        STATUS_OK
    );
    let read_unique = |ctx: &ScalarContext, handle: u64| -> u8 {
        let idx = (handle & 0xffff_ffff) as usize;
        assert!(!ctx.heap_slots.is_null() && idx < ctx.heap_capacity as usize);
        // SAFETY: `heap_slots` was synced by `heap_call`/`sync_to_context` and `idx < heap_capacity`.
        unsafe {
            *ctx.heap_slots.add(
                idx * wings_abi::HEAP_SLOT_BYTES as usize
                    + wings_abi::HEAP_SLOT_UNIQUE_OFFSET as usize,
            )
        }
    };
    assert_eq!(read_unique(&ctx, empty), 0);

    // Fresh cons cell [42] -> unique == 1.
    let mut c1 = empty;
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with writable `c1` holding a valid list tail.
        unsafe { heap_call(&mut ctx, HEAP_PREPEND_INT, 42, &mut c1) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c1), 1);

    // Prepending [99, 42] pins tail `c1` (unique -> 0) and marks head `c2` unique == 1.
    let mut c2 = c1;
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with writable `c2` holding a valid list tail.
        unsafe { heap_call(&mut ctx, HEAP_PREPEND_INT, 99, &mut c2) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c1), 0);
    assert_eq!(read_unique(&ctx, c2), 1);

    // Storing `c2` inside Pair(7, c2) pins `c2` (unique -> 0) and marks Pair unique == 1.
    let args = [0u64, 7, c2];
    let mut pair = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap`; `args` matches `Pair` schema and `pair` is writable.
        unsafe {
            heap_call(
                &mut ctx,
                wings_abi::HEAP_RECORD_NEW,
                args.as_ptr() as u64,
                &mut pair,
            )
        },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c2), 0);
    assert_eq!(read_unique(&ctx, pair), 1);

    // Committing `pair` as actor state pins `pair` (unique -> 0) so rollback can never clobber it.
    heap.commit_typed(wings_abi::ValueType::RecordRef(0), pair as i64)
        .unwrap();
    let mut ctx = context(&mut heap, &flag);
    heap.sync_to_context(&mut ctx);
    assert_eq!(read_unique(&ctx, pair), 0);

    // Fresh cons cell surviving GC is conservatively pinned (unique -> 0).
    rebind_heap(&mut ctx, &mut heap);
    let mut c3 = empty;
    assert_eq!(
        // SAFETY: `ctx` is freshly bound to `heap` with writable `c3` holding a valid list tail.
        unsafe { heap_call(&mut ctx, HEAP_PREPEND_INT, 77, &mut c3) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c3), 1);
    let root_slots = [c3];
    let frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: root_slots.as_ptr(),
        count: 1,
    };
    ctx.roots = &frame;
    let mut dummy = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap` with live `frame` rooting `c3` and writable `dummy`.
        unsafe { heap_call(&mut ctx, HEAP_COLLECT, 0, &mut dummy) },
        STATUS_OK
    );
    assert_eq!(read_unique(&ctx, c3), 0);

    drop((heap, acc, tenant));
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn format_string_fuses_parts_reuses_unique_slot_in_place_and_refunds_slack_on_commit() {
    let limits = Resources {
        bytes: 128 << 10,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let mut heap = AotHeap::new(&account, 4).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut ctx = context(&mut heap, &flag);
    ctx.remaining_steps = 100_000;
    ctx.slice_remaining = 100_000;

    // Allocate initial unique string "start:"
    let init_lit = "start:🚀";
    let mut out = 0u64;
    let init_args = [init_lit.as_ptr() as usize as i64, init_lit.len() as i64, 0];
    assert_eq!(
        // SAFETY: `ctx` is bound to `heap`; `init_lit` and `init_args` are live and `out` is writable.
        unsafe {
            heap_call(
                &mut ctx,
                wings_abi::HEAP_STRING_LITERAL,
                init_args.as_ptr() as usize as u64,
                &mut out,
            )
        },
        STATUS_OK
    );
    let mut acc = out;
    let initial_collections = heap.stats().collections;
    rebind_heap(&mut ctx, &mut heap);

    // Perform 200 in-place `FormatString` appends on a 4-slot heap without triggering GC!
    let sep = "#";
    for step in 0..200i64 {
        let mut scratch = [0u64; 2 + 6];
        scratch[0] = sep.as_ptr() as usize as u64;
        scratch[1] = (sep.len() as u64) | (3u64 << 32);
        // Piece 0: String(acc)
        scratch[2] = wings_abi::FORMAT_PIECE_STRING;
        scratch[3] = acc;
        // Piece 1: Literal("#")
        scratch[4] = wings_abi::FORMAT_PIECE_LITERAL | ((sep.len() as u64) << 32);
        scratch[5] = 0;
        // Piece 2: Int(step)
        scratch[6] = wings_abi::FORMAT_PIECE_INT;
        scratch[7] = step as u64;

        let mut next_out = 0u64;
        assert_eq!(
            // SAFETY: `ctx` is freshly bound to `heap`; `scratch` encodes 3 valid format pieces and `sep` is live.
            unsafe {
                heap_call(
                    &mut ctx,
                    wings_abi::HEAP_FORMAT_STRING | wings_abi::HEAP_OP_INPLACE_FLAG,
                    scratch.as_ptr() as usize as u64,
                    &mut next_out,
                )
            },
            STATUS_OK
        );
        // Same slot index reused with bumped generation.
        assert_eq!(next_out as u32, acc as u32);
        assert_ne!(next_out >> 32, acc >> 32);
        acc = next_out;
    }
    assert_eq!(heap.stats().collections, initial_collections);
    assert_eq!(heap.stats().allocated, 1);

    let mut expected = String::from(init_lit);
    for step in 0..200 {
        expected.push('#');
        expected.push_str(&step.to_string());
    }
    let acc_ref = heap.heap.import_reference(acc).unwrap();
    let (bytes, char_len) = heap.heap.string_view(acc_ref).unwrap();
    assert_eq!(bytes, expected.as_bytes());
    assert_eq!(char_len, expected.chars().count());

    // Committing shrinks over-reserved 2x amortized slack and pins unique -> 0.
    heap.commit_typed(wings_abi::ValueType::StringRef, acc as i64)
        .unwrap();
    rebind_heap(&mut ctx, &mut heap);
    let mut next_scratch = [0u64; 2 + 4];
    next_scratch[0] = sep.as_ptr() as usize as u64;
    next_scratch[1] = (sep.len() as u64) | (2u64 << 32);
    next_scratch[2] = wings_abi::FORMAT_PIECE_STRING;
    next_scratch[3] = acc;
    next_scratch[4] = wings_abi::FORMAT_PIECE_BOOL;
    next_scratch[5] = 1;
    let mut after_commit = 0u64;
    assert_eq!(
        // SAFETY: `ctx` is freshly bound to `heap`; `next_scratch` encodes 2 valid format pieces and `sep` is live.
        unsafe {
            heap_call(
                &mut ctx,
                wings_abi::HEAP_FORMAT_STRING | wings_abi::HEAP_OP_INPLACE_FLAG,
                next_scratch.as_ptr() as usize as u64,
                &mut after_commit,
            )
        },
        STATUS_OK
    );
    // Committed state was NOT mutated in place; a distinct slot was allocated!
    assert_ne!(after_commit as u32, acc as u32);
    assert_eq!(
        heap.heap.string_bytes(acc_ref).unwrap(),
        expected.as_bytes()
    );

    drop((heap, account, tenant));
    assert_eq!(runtime.used(), Resources::default());
}
