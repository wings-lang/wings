use wings_abi::{
    ChildRestart, DecodedEffectOp, DecodedHeapOp, DynamicChildSpec, EFFECT_TRY_FLAG, EffectOp,
    FaultStack, HEAP_OP_INPLACE_FLAG, HEAP_STDLIB_BASE, HandlerKind, HeapOp, InvalidEffectOp,
    InvalidHeapOp, InvalidStatusCode, MAX_ACTOR_GENERATION, MAX_ACTOR_SLOTS, MAX_DYNAMIC_CHILDREN,
    MAX_FAULT_FRAMES, MAX_MAP_SCHEMAS, MAX_NAME_BYTES, MAX_RECORD_FIELDS, MAX_RECORD_SCHEMAS,
    MAX_REQUEST_GENERATION, MAX_REQUEST_SLOTS, MAX_SUPERVISOR_CHILDREN, MAX_SUPERVISOR_RESTARTS,
    MAX_SUPERVISOR_WITHIN_MS, MapSchema, RecordSchema, SchemaSet, StatusCode, SupervisorChildSpec,
    SupervisorSpec, SupervisorStrategy, TypeSchemas, ValueType, contains_request_id,
    decode_actor_handler, decode_capability, decode_monitor_handle, decode_reply_handle,
    decode_request_capability, decode_timer_handle, encode_actor_handler, encode_capability,
    encode_monitor_handle, encode_reply_handle, encode_request_capability, encode_timer_handle,
    expand_record_schema, is_request_handle, is_supported_context_type, type_contains_map,
    valid_name, validate_schemas, validate_supervisor_spec,
};

#[test]
fn actor_and_request_capabilities_roundtrip_and_reject_invalid_bits() {
    let inst = 0xABCu64;

    // Actor capability boundary values.
    for (slot, generation) in [
        (0, 1),
        (1, 1),
        (MAX_ACTOR_SLOTS - 1, MAX_ACTOR_GENERATION),
        (42, 9999),
    ] {
        let cap = encode_capability(inst, slot, generation).unwrap();
        assert!(cap > 0);
        assert!(!is_request_handle(cap));
        assert_eq!(
            decode_capability(inst, cap),
            Some((slot as usize, generation))
        );
        // Instance tag only compares low 12 bits; matching low 12 bits decodes, different tag fails.
        assert_eq!(
            decode_capability(inst | (1 << 12), cap),
            Some((slot as usize, generation))
        );
        assert_eq!(decode_capability(inst ^ 1, cap), None);
        assert_eq!(decode_request_capability(inst, cap), None);
    }

    // Out-of-bounds actor slots and generations.
    assert_eq!(encode_capability(inst, MAX_ACTOR_SLOTS, 1), None);
    assert_eq!(encode_capability(inst, 0, 0), None);
    assert_eq!(encode_capability(inst, 0, MAX_ACTOR_GENERATION + 1), None);
    assert_eq!(decode_capability(inst, 0), None);
    assert_eq!(decode_capability(inst, -1), None);

    // Request capability boundary values.
    for (slot, generation) in [
        (0, 1),
        (MAX_REQUEST_SLOTS - 1, MAX_REQUEST_GENERATION),
        (17, 123_456),
    ] {
        let req = encode_request_capability(inst, slot, generation).unwrap();
        assert!(req > 0);
        assert!(is_request_handle(req));
        assert_eq!(
            decode_request_capability(inst, req),
            Some((slot as usize, generation))
        );
        assert_eq!(decode_request_capability(inst ^ 1, req), None);
        assert_eq!(decode_capability(inst, req), None);
    }
    assert_eq!(encode_request_capability(inst, MAX_REQUEST_SLOTS, 1), None);
    assert_eq!(encode_request_capability(inst, 0, 0), None);
    assert_eq!(
        encode_request_capability(inst, 0, MAX_REQUEST_GENERATION + 1),
        None
    );
    assert_eq!(decode_request_capability(inst, 0), None);
    assert_eq!(decode_request_capability(inst, -5), None);
}

#[test]
fn timer_monitor_and_reply_handles_are_mutually_disjoint() {
    let inst = 7u64;

    let max_seq = (1u64 << 42) - 1;
    let t_min = encode_timer_handle(inst, 0, 1).unwrap();
    let t_max = encode_timer_handle(inst, 15, max_seq).unwrap();
    assert!(is_request_handle(t_min));
    assert_eq!(decode_timer_handle(inst, t_min), Some((0, 1)));
    assert_eq!(decode_timer_handle(inst, t_max), Some((15, max_seq)));
    assert_eq!(decode_timer_handle(inst + 1, t_min), None);
    assert_eq!(decode_monitor_handle(inst, t_min), None);
    assert_eq!(decode_reply_handle(inst, t_min), None);
    assert_eq!(encode_timer_handle(inst, 16, 1), None);
    assert_eq!(encode_timer_handle(inst, 0, 0), None);
    assert_eq!(encode_timer_handle(inst, 0, max_seq + 1), None);

    let max_id = (1u64 << 46) - 1;
    let mon = encode_monitor_handle(inst, max_id).unwrap();
    let rep = encode_reply_handle(inst, max_id).unwrap();
    assert_eq!(decode_monitor_handle(inst, mon), Some(max_id));
    assert_eq!(decode_monitor_handle(inst, rep), None);
    assert_eq!(decode_timer_handle(inst, mon), None);
    assert_eq!(decode_reply_handle(inst, mon), None);

    assert_eq!(decode_reply_handle(inst, rep), Some(max_id));
    assert_eq!(decode_reply_handle(inst + 1, rep), None);
    assert_eq!(decode_timer_handle(inst, rep), None);

    assert_eq!(encode_monitor_handle(inst, 0), None);
    assert_eq!(encode_monitor_handle(inst, max_id + 1), None);
    assert_eq!(encode_reply_handle(inst, 0), None);
    assert_eq!(encode_reply_handle(inst, max_id + 1), None);
}

#[test]
fn status_effect_and_heap_opcodes_validate_all_variants_and_flags() {
    // StatusCode 0..=19 dense bijection.
    for raw in 0..=19u32 {
        let code = StatusCode::try_from(raw).unwrap();
        assert_eq!(u32::from(code), raw);
        assert_eq!(StatusCode::from_u32(raw), Some(code));
    }
    let bad_status = StatusCode::try_from(20).unwrap_err();
    assert_eq!(bad_status, InvalidStatusCode(20));
    assert!(bad_status.to_string().contains("20"));

    // EffectOp 0..=24 dense bijection & EFFECT_TRY_FLAG rules.
    let expected_try_ops = [
        EffectOp::SendSelf,
        EffectOp::Send,
        EffectOp::SendActor,
        EffectOp::SendAfterSelf,
        EffectOp::SendAfter,
        EffectOp::SendAfterActor,
        EffectOp::Request,
        EffectOp::RequestActor,
        EffectOp::SpawnSelf,
        EffectOp::SpawnActor,
        EffectOp::Monitor,
        EffectOp::AsyncHostcall,
    ];
    for raw in 0..=24u32 {
        let op = EffectOp::try_from(raw).unwrap();
        assert_eq!(u32::from(op), raw);
        let plain = DecodedEffectOp::try_from(raw).unwrap();
        assert_eq!(plain, DecodedEffectOp::plain(op));
        assert_eq!(plain.encode(), raw);

        let flagged = raw | EFFECT_TRY_FLAG;
        if expected_try_ops.contains(&op) {
            assert!(op.supports_try());
            let decoded = DecodedEffectOp::decode(flagged).unwrap();
            assert_eq!(decoded, DecodedEffectOp::new(op, true).unwrap());
            assert_eq!(decoded.encode(), flagged);
        } else {
            assert!(!op.supports_try());
            let err = DecodedEffectOp::decode(flagged).unwrap_err();
            assert_eq!(
                err,
                InvalidEffectOp::UnsupportedTryFlag { op, raw: flagged }
            );
            assert!(err.to_string().contains("EFFECT_TRY_FLAG"));
        }
    }
    assert_eq!(
        EffectOp::try_from(25),
        Err(InvalidEffectOp::UnknownOpcode(25))
    );
    assert_eq!(
        DecodedEffectOp::decode(25 | EFFECT_TRY_FLAG),
        Err(InvalidEffectOp::UnknownOpcode(25 | EFFECT_TRY_FLAG))
    );

    // HeapOp 2..=68 dense bijection, reserved 0/1, inplace flag & stdlib range.
    assert_eq!(HeapOp::from_u32(0), None);
    assert_eq!(HeapOp::from_u32(1), None);
    assert_eq!(HeapOp::from_u32(69), None);
    let expected_inplace = [
        HeapOp::ReplaceByte,
        HeapOp::ReplaceI64Be,
        HeapOp::ConcatStrings,
        HeapOp::FormatString,
        HeapOp::MapSet,
    ];
    for raw in 2..=68u32 {
        let op = HeapOp::try_from(raw).unwrap();
        assert_eq!(u32::from(op), raw);
        let plain = DecodedHeapOp::try_from(raw).unwrap();
        assert_eq!(plain, DecodedHeapOp::BuiltIn { op, inplace: false });
        assert_eq!(plain.encode(), raw);

        let flagged = raw | HEAP_OP_INPLACE_FLAG;
        if expected_inplace.contains(&op) {
            assert!(op.supports_inplace());
            let decoded = DecodedHeapOp::decode(flagged).unwrap();
            assert_eq!(decoded, DecodedHeapOp::BuiltIn { op, inplace: true });
            assert_eq!(decoded.encode(), flagged);
        } else {
            assert!(!op.supports_inplace());
            let err = DecodedHeapOp::decode(flagged).unwrap_err();
            assert_eq!(
                err,
                InvalidHeapOp::UnsupportedInplaceFlag { op, raw: flagged }
            );
            assert!(err.to_string().contains("HEAP_OP_INPLACE_FLAG"));
        }
    }

    // Stdlib extension range.
    let stdlib_0 = DecodedHeapOp::decode(HEAP_STDLIB_BASE).unwrap();
    assert_eq!(stdlib_0, DecodedHeapOp::Stdlib(0));
    assert_eq!(stdlib_0.encode(), HEAP_STDLIB_BASE);

    let stdlib_39 = DecodedHeapOp::decode(HEAP_STDLIB_BASE + 39).unwrap();
    assert_eq!(stdlib_39, DecodedHeapOp::Stdlib(39));
    assert_eq!(stdlib_39.encode(), HEAP_STDLIB_BASE + 39);

    let bad_stdlib =
        DecodedHeapOp::decode((HEAP_STDLIB_BASE + 5) | HEAP_OP_INPLACE_FLAG).unwrap_err();
    assert_eq!(
        bad_stdlib,
        InvalidHeapOp::InplaceOnStdlib((HEAP_STDLIB_BASE + 5) | HEAP_OP_INPLACE_FLAG)
    );
    assert!(bad_stdlib.to_string().contains("stdlib"));
}

#[test]
fn value_types_fault_stack_and_actor_handler_encoding() {
    assert!(ValueType::Int.accepts(i64::MIN));
    assert!(ValueType::Float.accepts(42));
    assert!(ValueType::Bool.accepts(0));
    assert!(ValueType::Bool.accepts(1));
    assert!(!ValueType::Bool.accepts(2));
    assert!(ValueType::Unit.accepts(0));
    assert!(!ValueType::Unit.accepts(1));
    assert!(!ValueType::Pid.accepts(1));
    assert!(ValueType::Pid.accepts_state(0));
    assert!(ValueType::Pid.accepts_state(123));
    assert!(!ValueType::Pid.accepts_state(-1));

    let req = encode_request_capability(1, 0, 1).unwrap();
    assert!(ValueType::RequestId.accepts_state(0));
    assert!(ValueType::RequestId.accepts_state(req));
    assert!(!ValueType::RequestId.accepts_state(1));
    assert!(!ValueType::RequestId.is_supported_reply());
    assert!(ValueType::JsonRef.is_supported_reply());

    for ref_ty in [
        ValueType::ListRef(0),
        ValueType::BytesRef,
        ValueType::StringRef,
        ValueType::RecordRef(0),
        ValueType::MapRef(0),
        ValueType::JsonRef,
    ] {
        assert!(ref_ty.is_reference());
        assert!(!ref_ty.accepts(0));
    }
    assert!(ValueType::ListRef(0).is_list());
    assert!(ValueType::ListRef(0).uses_list_payload());
    assert!(ValueType::MapRef(0).is_map());
    assert!(ValueType::MapRef(0).uses_list_payload());
    assert!(!ValueType::StringRef.uses_list_payload());

    assert!(!HandlerKind::Message.is_system());
    assert!(!HandlerKind::Request.is_system());
    assert!(HandlerKind::Reply.is_system());
    assert!(HandlerKind::Down.is_system());
    assert!(HandlerKind::Supervisor.is_system());

    assert!(valid_name("worker"));
    assert!(valid_name(&"a".repeat(MAX_NAME_BYTES)));
    assert!(!valid_name(""));
    assert!(!valid_name(&"a".repeat(MAX_NAME_BYTES + 1)));
    assert!(!valid_name("bad\0name"));

    assert!(is_supported_context_type(ValueType::Pid));
    assert!(is_supported_context_type(ValueType::JsonRef));
    assert!(!is_supported_context_type(ValueType::Unit));
    assert!(!is_supported_context_type(ValueType::RequestId));
    assert!(!is_supported_context_type(ValueType::ListRef(0)));

    // FaultStack ring buffer keeps the innermost MAX_FAULT_FRAMES entries.
    let mut stack = FaultStack::default();
    assert_eq!(stack.frames().count(), 0);
    for id in 1u32..=(MAX_FAULT_FRAMES as u32 + 10) {
        let slot = (stack.depth as usize) & (MAX_FAULT_FRAMES - 1);
        stack.frames[slot] = id;
        stack.depth += 1;
    }
    let collected: Vec<u32> = stack.frames().collect();
    assert_eq!(collected.len(), MAX_FAULT_FRAMES);
    assert_eq!(collected[0], MAX_FAULT_FRAMES as u32 + 10);
    assert_eq!(*collected.last().unwrap(), 11);
    stack.clear();
    assert_eq!(stack.frames().count(), 0);

    // Actor/handler encoding.
    let enc = encode_actor_handler(0x1234, 0xABCD).unwrap();
    assert_eq!(decode_actor_handler(enc as usize), (0x1234, 0xABCD));
    assert!(encode_actor_handler(usize::from(u16::MAX) + 1, 0).is_err());
    assert!(encode_actor_handler(0, usize::from(u16::MAX) + 1).is_err());
}

#[test]
fn supervisor_spec_validation_enforces_all_bounds() {
    let child = |name: &str, actor: &str, start_handler: u16| SupervisorChildSpec {
        name: name.into(),
        actor: actor.into(),
        restart: ChildRestart::Permanent,
        start_handler,
    };
    let valid_static = SupervisorSpec {
        strategy: SupervisorStrategy::OneForOne,
        max_restarts: MAX_SUPERVISOR_RESTARTS,
        within_ms: MAX_SUPERVISOR_WITHIN_MS,
        children: vec![child("w1", "Worker", 0)],
        dynamic: None,
    };
    assert!(validate_supervisor_spec(&valid_static).is_ok());

    // Dynamic-only supervisor is valid.
    let valid_dynamic = SupervisorSpec {
        strategy: SupervisorStrategy::RestForOne,
        max_restarts: 0,
        within_ms: 1,
        children: vec![],
        dynamic: Some(DynamicChildSpec {
            actor: "Worker".into(),
            restart: ChildRestart::Transient,
            max_children: MAX_DYNAMIC_CHILDREN,
        }),
    };
    assert!(validate_supervisor_spec(&valid_dynamic).is_ok());

    // Boundary rejections.
    let mut bad = valid_static.clone();
    bad.max_restarts = MAX_SUPERVISOR_RESTARTS + 1;
    assert!(validate_supervisor_spec(&bad).is_err());

    let mut bad = valid_static.clone();
    bad.within_ms = 0;
    assert!(validate_supervisor_spec(&bad).is_err());
    bad.within_ms = MAX_SUPERVISOR_WITHIN_MS + 1;
    assert!(validate_supervisor_spec(&bad).is_err());

    let mut bad = valid_static.clone();
    bad.children.clear();
    assert!(validate_supervisor_spec(&bad).is_err());

    let mut bad = valid_static.clone();
    bad.children = (0..=MAX_SUPERVISOR_CHILDREN)
        .map(|i| child(&format!("c{i}"), "Worker", i as u16))
        .collect();
    assert!(validate_supervisor_spec(&bad).is_err());

    let mut bad = valid_static.clone();
    bad.children.push(child("w1", "Worker", 1));
    assert!(validate_supervisor_spec(&bad).is_err());

    let mut bad = valid_static.clone();
    bad.children[0].actor = String::new();
    assert!(validate_supervisor_spec(&bad).is_err());

    let mut bad = valid_dynamic.clone();
    bad.dynamic.as_mut().unwrap().max_children = 0;
    assert!(validate_supervisor_spec(&bad).is_err());
    bad.dynamic.as_mut().unwrap().max_children = MAX_DYNAMIC_CHILDREN + 1;
    assert!(validate_supervisor_spec(&bad).is_err());
    bad.dynamic.as_mut().unwrap().max_children = 1;
    bad.dynamic.as_mut().unwrap().actor = "bad\nactor".into();
    assert!(validate_supervisor_spec(&bad).is_err());
}

#[test]
fn schema_validation_expansion_and_transitivity_helpers() {
    let rec = |name: &str, fields: Vec<(&str, ValueType)>| RecordSchema {
        name: name.into(),
        fields: fields.into_iter().map(|(k, v)| (k.into(), v)).collect(),
    };

    // Nested record expansion and node count limits.
    let records = vec![
        rec("Leaf", vec![("a", ValueType::Int), ("b", ValueType::Bool)]),
        rec(
            "Outer",
            vec![
                ("leaf", ValueType::RecordRef(0)),
                ("s", ValueType::StringRef),
            ],
        ),
    ];
    let exp = expand_record_schema(&records, 1).unwrap();
    assert_eq!(exp.count, 3);
    assert_eq!(
        &exp.fields[..3],
        &[ValueType::Int, ValueType::Bool, ValueType::StringRef]
    );
    assert!(expand_record_schema(&records, 9).is_err());

    let req_records = vec![rec("$State", vec![("r", ValueType::RequestId)])];
    assert!(
        expand_record_schema(&req_records, 0)
            .unwrap_err()
            .contains("RequestId")
    );

    // contains_request_id & type_contains_map & is_scalar_list.
    let schemas = TypeSchemas {
        records: vec![
            rec("$State", vec![("req", ValueType::RequestId)]),
            rec("HasMap", vec![("m", ValueType::MapRef(0))]),
        ],
        lists: vec![
            ValueType::Int,
            ValueType::Float,
            ValueType::RecordRef(0),
            ValueType::RecordRef(1),
        ],
        maps: vec![MapSchema {
            key: ValueType::StringRef,
            value: ValueType::Int,
        }],
    };
    let view = schemas.as_ref();
    assert!(validate_schemas(view).is_ok());
    assert!(view.is_scalar_list(ValueType::ListRef(0)));
    assert!(view.is_scalar_list(ValueType::ListRef(1)));
    assert!(!view.is_scalar_list(ValueType::ListRef(2)));
    assert!(contains_request_id(ValueType::ListRef(2), view));
    assert!(!contains_request_id(ValueType::ListRef(3), view));
    assert!(type_contains_map(ValueType::ListRef(3), view));
    assert!(!type_contains_map(ValueType::ListRef(0), view));

    // Reject RequestId in non-$State/$Submit$ record.
    let bad_req = TypeSchemas {
        records: vec![rec("User", vec![("r", ValueType::RequestId)])],
        ..Default::default()
    };
    assert!(validate_schemas(bad_req.as_ref()).is_err());

    // Reject forward record reference and record > MAX_RECORD_FIELDS.
    let bad_fwd = TypeSchemas {
        records: vec![
            rec("A", vec![("b", ValueType::RecordRef(1))]),
            rec("B", vec![("x", ValueType::Int)]),
        ],
        ..Default::default()
    };
    assert!(validate_schemas(bad_fwd.as_ref()).is_err());

    let too_many_fields = TypeSchemas {
        records: vec![rec(
            "Wide",
            (0..=MAX_RECORD_FIELDS)
                .map(|i| {
                    (
                        Box::leak(format!("f{i}").into_boxed_str()) as &str,
                        ValueType::Int,
                    )
                })
                .collect(),
        )],
        ..Default::default()
    };
    assert!(validate_schemas(too_many_fields.as_ref()).is_err());

    // Reject invalid map key (Bool/Float) and Unit map value.
    let bad_map_key = TypeSchemas {
        maps: vec![MapSchema {
            key: ValueType::Bool,
            value: ValueType::Int,
        }],
        ..Default::default()
    };
    assert!(validate_schemas(bad_map_key.as_ref()).is_err());

    let bad_map_val = TypeSchemas {
        maps: vec![MapSchema {
            key: ValueType::Int,
            value: ValueType::Unit,
        }],
        ..Default::default()
    };
    assert!(validate_schemas(bad_map_val.as_ref()).is_err());

    // Reject mutual cycle through record -> list -> record.
    let cyclic = TypeSchemas {
        records: vec![rec("Node", vec![("children", ValueType::ListRef(0))])],
        lists: vec![ValueType::RecordRef(0)],
        maps: vec![],
    };
    assert!(
        validate_schemas(cyclic.as_ref())
            .unwrap_err()
            .contains("cycle or depth exceeded")
    );

    // Reject > MAX_RECORD_SCHEMAS and > MAX_MAP_SCHEMAS.
    let too_many_records = TypeSchemas {
        records: (0..=MAX_RECORD_SCHEMAS)
            .map(|i| rec(&format!("R{i}"), vec![]))
            .collect(),
        ..Default::default()
    };
    assert!(validate_schemas(too_many_records.as_ref()).is_err());

    let too_many_maps = TypeSchemas {
        maps: vec![
            MapSchema {
                key: ValueType::Int,
                value: ValueType::Int,
            };
            MAX_MAP_SCHEMAS + 1
        ],
        ..Default::default()
    };
    assert!(validate_schemas(too_many_maps.as_ref()).is_err());
    assert!(SchemaSet::EMPTY.records.is_empty());
}
