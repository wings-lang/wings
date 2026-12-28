use super::*;

// Frame slots/count are read through raw pointers during GC, so incremental
// writes only look unused to static analysis.
#[allow(unused_assignments)]
#[test]
fn multi_buffer_messages_and_record_replies_share_arcs_zero_copy_and_preserve_char_len() {
    let schemas = [wings_abi::RecordSchema {
        name: "Bundle".into(),
        fields: vec![
            ("s1".into(), wings_abi::ValueType::StringRef),
            ("small".into(), wings_abi::ValueType::StringRef),
            ("raw".into(), wings_abi::ValueType::BytesRef),
            ("s2".into(), wings_abi::ValueType::StringRef),
        ],
    }];
    let limits = Resources {
        bytes: 4 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let s_acc = tenant.process(limits).unwrap();
    let r_acc = tenant.process(limits).unwrap();
    let mut sender = AotHeap::new_with_records(&s_acc, 16, &schemas).unwrap();
    let mut receiver = AotHeap::new_with_records(&r_acc, 16, &schemas).unwrap();
    let flag = std::sync::atomic::AtomicU32::new(0);
    let mut s_ctx = context(&mut sender, &flag);
    s_ctx.slow_path = Some(resume_one_step);
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);

    let text1 = "中".repeat(400); // 1200 bytes, 400 chars
    let small = "é!"; // 3 bytes, 2 chars (inline < SHARED_BYTES_THRESHOLD)
    let raw_bytes = vec![0x5Au8; 1500];
    let text2 = "😀a".repeat(250); // 1250 bytes, 500 chars

    // Root references in a frame from the start: with the small initial heap
    // capacity, allocation during creation can trigger GC before later roots exist.
    let mut s_roots = [0u64; 5];
    let mut s_frame = ShadowFrame {
        previous: std::ptr::null(),
        slots: s_roots.as_ptr(),
        count: 0,
    };
    s_ctx.roots = &s_frame;
    s_ctx.slow_path = Some(collect_on_resume);

    // SAFETY: `s_ctx` is bound to `sender`; `text1` bytes stay live for the call and `s_frame` is valid.
    let (_, s1) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [text1.as_ptr() as usize as i64, text1.len() as i64, 0],
        )
    };
    s_roots[0] = s1;
    s_frame.slots = s_roots.as_ptr();
    s_frame.count = 1;
    s_ctx.roots = &s_frame;
    // SAFETY: `s_ctx` is bound to `sender`; `small` bytes stay live and `s_frame` is freshly rebound.
    let (_, sm) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [small.as_ptr() as usize as i64, small.len() as i64, 0],
        )
    };
    s_roots[1] = sm;
    s_frame.slots = s_roots.as_ptr();
    s_frame.count = 2;
    s_ctx.roots = &s_frame;
    // SAFETY: `s_ctx` is bound to `sender` with freshly rebound `s_frame` roots.
    let (_, b1) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_FILL_BYTES,
            [raw_bytes.len() as i64, 0x5A, 0],
        )
    };
    s_roots[2] = b1;
    s_frame.slots = s_roots.as_ptr();
    s_frame.count = 3;
    s_ctx.roots = &s_frame;
    // SAFETY: `s_ctx` is bound to `sender`; `text2` bytes stay live and `s_frame` is freshly rebound.
    let (_, s2) = unsafe {
        bytes(
            &mut s_ctx,
            wings_abi::HEAP_STRING_LITERAL,
            [text2.as_ptr() as usize as i64, text2.len() as i64, 0],
        )
    };
    s_roots[3] = s2;
    s_frame.slots = s_roots.as_ptr();
    s_frame.count = 4;
    s_ctx.roots = &s_frame;

    // 1. Multi-argument actor message export + import shares all 3 >=1KB buffers zero-copy.
    let mut msg_args = [s1 as i64, sm as i64, b1 as i64, s2 as i64];
    // SAFETY: `s_ctx` is bound to `sender` with valid `s_frame`; `msg_args` holds 4 rooted handles.
    let msg_payload = unsafe { export_buffers(&mut s_ctx, &mut msg_args, 0b0100, 0b1011) }.unwrap();
    assert_eq!(msg_payload.shared_mask, 0b1101);
    assert_eq!(msg_payload.validated_utf8_mask, 0b1011);

    let ptr_s1 = sender
        .heap
        .string_bytes(sender.heap.import_reference(s1).unwrap())
        .unwrap()
        .as_ptr();
    let ptr_b1 = sender
        .heap
        .bytes(sender.heap.import_reference(b1).unwrap())
        .unwrap()
        .as_ptr();
    let ptr_s2 = sender
        .heap
        .string_bytes(sender.heap.import_reference(s2).unwrap())
        .unwrap()
        .as_ptr();

    // SAFETY: `r_ctx` is bound to `receiver` with null roots; `msg_payload` matches `msg_args`.
    unsafe {
        import_arguments(
            &mut r_ctx,
            &mut msg_args,
            &ListPayload::default(),
            &msg_payload,
        )
    }
    .unwrap();

    let r_s1 = receiver.heap.import_reference(msg_args[0] as u64).unwrap();
    let r_sm = receiver.heap.import_reference(msg_args[1] as u64).unwrap();
    let r_b1 = receiver.heap.import_reference(msg_args[2] as u64).unwrap();
    let r_s2 = receiver.heap.import_reference(msg_args[3] as u64).unwrap();
    assert_eq!(receiver.heap.string_bytes(r_s1).unwrap().as_ptr(), ptr_s1);
    assert_eq!(receiver.heap.bytes(r_b1).unwrap().as_ptr(), ptr_b1);
    assert_eq!(receiver.heap.string_bytes(r_s2).unwrap().as_ptr(), ptr_s2);
    assert_eq!(receiver.heap.string_view(r_s1).unwrap().1, 400);
    assert_eq!(receiver.heap.string_view(r_sm).unwrap().1, 2);
    assert_eq!(receiver.heap.string_view(r_s2).unwrap().1, 500);

    // 2. Multi-field RecordReply export + completion import also shares all 3 >=1KB buffers zero-copy.
    rebind_heap(&mut s_ctx, &mut sender);
    let rec_args = [0u64, s1, sm, b1, s2];
    let mut rec_handle = 0u64;
    assert_eq!(
        // SAFETY: `s_ctx` is freshly bound to `sender`; `rec_args` matches `Bundle` schema and `rec_handle` is writable.
        unsafe {
            heap_call(
                &mut s_ctx,
                wings_abi::HEAP_RECORD_NEW,
                rec_args.as_ptr() as u64,
                &mut rec_handle,
            )
        },
        STATUS_OK
    );
    s_roots[4] = rec_handle;
    s_frame.count = 5;
    s_frame.slots = s_roots.as_ptr();
    s_ctx.roots = &s_frame;
    let type_schemas = std::sync::Arc::new(wings_abi::TypeSchemas {
        records: schemas.to_vec(),
        lists: Vec::new(),
        maps: Vec::new(),
    });
    // SAFETY: `s_ctx` is bound to `sender` with `rec_handle` rooted in `s_frame`.
    let rec_reply = unsafe {
        export_record_reply(
            &mut s_ctx,
            rec_handle as i64,
            0,
            std::sync::Arc::clone(&type_schemas),
        )
    }
    .unwrap();
    assert_eq!(rec_reply.shared_mask(), 0b1101);
    let vals: Vec<_> = rec_reply.values().collect();
    assert_eq!(
        vals,
        vec![
            crate::MessageValue::String(&text1),
            crate::MessageValue::String(small),
            crate::MessageValue::Bytes(&raw_bytes),
            crate::MessageValue::String(&text2),
        ]
    );

    let mut completion =
        crate::RecordReply::completion(Some(&rec_reply), 0, (*type_schemas).as_ref(), 77, 0)
            .unwrap();
    receiver.clear_incoming();
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);
    // SAFETY: `r_ctx` is freshly bound to `receiver`; `completion` arguments and payloads are aligned.
    unsafe {
        import_arguments(
            &mut r_ctx,
            &mut completion.arguments[..completion.count],
            &completion.lists,
            &completion.bytes,
        )
    }
    .unwrap();
    let c_s1 = receiver
        .heap
        .import_reference(completion.arguments[2] as u64)
        .unwrap();
    let c_sm = receiver
        .heap
        .import_reference(completion.arguments[3] as u64)
        .unwrap();
    let c_b1 = receiver
        .heap
        .import_reference(completion.arguments[4] as u64)
        .unwrap();
    let c_s2 = receiver
        .heap
        .import_reference(completion.arguments[5] as u64)
        .unwrap();
    assert_eq!(receiver.heap.string_bytes(c_s1).unwrap().as_ptr(), ptr_s1);
    assert_eq!(receiver.heap.bytes(c_b1).unwrap().as_ptr(), ptr_b1);
    assert_eq!(receiver.heap.string_bytes(c_s2).unwrap().as_ptr(), ptr_s2);
    assert_eq!(receiver.heap.string_view(c_s1).unwrap().1, 400);
    assert_eq!(receiver.heap.string_view(c_sm).unwrap().1, 2);
    assert_eq!(receiver.heap.string_view(c_s2).unwrap().1, 500);

    // 3. Single-value StringReply completion also shares Arc<[u8]> zero-copy with cached char_len.
    let mut single_arg = [s1 as i64];
    // SAFETY: `s_ctx` is still bound to `sender` with `s1` rooted in `s_frame`.
    let single_payload = unsafe { export_buffers(&mut s_ctx, &mut single_arg, 0, 1) }.unwrap();
    let str_reply = crate::StringReply::from_validated_payload(&s_acc, single_payload).unwrap();
    let single_comp = BytePayload::string_completion(Some(str_reply));
    let mut comp_args = [77, 0, ListPayload::encode(0, text1.len())];
    receiver.clear_incoming();
    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slow_path = Some(resume_one_step);
    // SAFETY: `r_ctx` is freshly bound to `receiver`; `single_comp` matches `comp_args[2]`.
    unsafe {
        import_arguments(
            &mut r_ctx,
            &mut comp_args,
            &ListPayload::default(),
            &single_comp,
        )
    }
    .unwrap();
    let single_ref = receiver.heap.import_reference(comp_args[2] as u64).unwrap();
    assert_eq!(
        receiver.heap.string_bytes(single_ref).unwrap().as_ptr(),
        ptr_s1
    );
    assert_eq!(receiver.heap.string_view(single_ref).unwrap().1, 400);

    drop((
        single_comp,
        completion,
        rec_reply,
        msg_payload,
        sender,
        receiver,
        s_acc,
        r_acc,
        tenant,
    ));
    assert_eq!(runtime.used(), Resources::default());
}
