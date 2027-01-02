use std::mem::{align_of, offset_of, size_of};
use std::sync::atomic::AtomicU32;

use wings_abi::{
    DEFAULT_MAX_STEPS, HeapCall, SCALAR_ABI_VERSION, STATUS_BUDGET_EXHAUSTED, STATUS_CANCELLED,
    STATUS_DIVISION_BY_ZERO, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_CONTROL, STATUS_INVALID_ROOT,
    STATUS_OK, STATUS_OVERFLOW, STATUS_STACK_EXHAUSTED, ScalarContext, ScalarEntry, ScalarOutput,
    ScalarSlowPath, ShadowFrame, ValueType, host_target,
};

#[test]
fn named_record_schema_limits_and_nominal_indices_are_explicit() {
    use wings_abi::{RecordSchema, SchemaSet, validate_schemas};
    let mut schemas = vec![
        RecordSchema {
            name: "A".into(),
            fields: vec![("value".into(), ValueType::Int)],
        },
        RecordSchema {
            name: "B".into(),
            fields: vec![
                ("nested".into(), ValueType::RecordRef(0)),
                ("peer".into(), ValueType::Pid),
            ],
        },
    ];
    validate_schemas(SchemaSet::records_only(&schemas)).unwrap();
    assert!(ValueType::RecordRef(0).is_reference());
    assert!(!ValueType::RecordRef(0).accepts(1));
    assert!(ValueType::Pid.is_supported_reply());
    assert!(!ValueType::RequestId.is_supported_reply());
    assert_eq!(
        wings_abi::decode_actor_handler(wings_abi::encode_actor_handler(31, 511).unwrap() as usize),
        (31, 511)
    );
    assert!(wings_abi::encode_actor_handler(usize::from(u16::MAX) + 1, 0).is_err());
    assert!(wings_abi::encode_actor_handler(0, usize::from(u16::MAX) + 1).is_err());
    let max_slot = wings_abi::MAX_ACTOR_SLOTS - 1;
    let max_gen = wings_abi::MAX_ACTOR_GENERATION;
    assert_eq!(wings_abi::MAX_ACTOR_SLOTS, 1 << 21);
    let cap = wings_abi::encode_capability(7, max_slot, max_gen).unwrap();
    assert!(cap > 0);
    assert_eq!(
        wings_abi::decode_capability(7, cap),
        Some((max_slot as usize, max_gen))
    );
    assert_eq!(wings_abi::decode_capability(8, cap), None);
    assert_eq!(wings_abi::decode_request_capability(7, cap), None);
    assert_eq!(wings_abi::decode_capability(7, 0), None);
    assert_eq!(wings_abi::decode_capability(7, -1), None);
    assert_eq!(wings_abi::encode_capability(7, max_slot + 1, 1), None);
    assert_eq!(wings_abi::encode_capability(7, 0, max_gen + 1), None);
    assert_eq!(wings_abi::encode_capability(7, 0, 0), None);
    let max_req_slot = wings_abi::MAX_REQUEST_SLOTS - 1;
    let max_req_gen = wings_abi::MAX_REQUEST_GENERATION;
    assert!(
        max_req_gen > u64::from(u32::MAX),
        "request generations outgrow 32 bits"
    );
    let request = wings_abi::encode_request_capability(7, max_req_slot, max_req_gen).unwrap();
    assert!(request > 0);
    assert_eq!(
        wings_abi::decode_request_capability(7, request),
        Some((max_req_slot as usize, max_req_gen))
    );
    assert_eq!(wings_abi::decode_capability(7, request), None);
    assert_eq!(
        wings_abi::encode_request_capability(7, max_req_slot + 1, 1),
        None
    );
    assert_eq!(
        wings_abi::encode_request_capability(7, 0, max_req_gen + 1),
        None
    );
    for invalid in [
        ValueType::RecordRef(1),
        ValueType::RecordRef(u16::MAX),
        ValueType::RequestId,
    ] {
        schemas[1].fields[0].1 = invalid;
        assert!(validate_schemas(SchemaSet::records_only(&schemas)).is_err());
    }
    let schemas: Vec<_> = (0..32)
        .map(|index| RecordSchema {
            name: format!("Record{index}"),
            fields: (0..wings_abi::MAX_RECORD_FIELDS)
                .map(|field| (format!("field{field}"), ValueType::Int))
                .collect(),
        })
        .collect();
    validate_schemas(SchemaSet::records_only(&schemas)).unwrap();
    let mut excess = schemas.clone();
    excess.push(schemas[0].clone());
    assert!(validate_schemas(SchemaSet::records_only(&excess)).is_err());
    let mut excess = schemas;
    excess[0].fields.push(("extra".into(), ValueType::Int));
    assert!(validate_schemas(SchemaSet::records_only(&excess)).is_err());
}

#[test]
fn named_record_reply_expansion_is_bounded_and_preserves_flat_leaf_types() {
    use wings_abi::{RecordSchema, expand_record_schema};
    let records = vec![
        RecordSchema {
            name: "Leaf".into(),
            fields: vec![
                ("value".into(), ValueType::Int),
                ("label".into(), ValueType::StringRef),
            ],
        },
        RecordSchema {
            name: "Reply".into(),
            fields: vec![
                ("head".into(), ValueType::Bool),
                ("nested".into(), ValueType::RecordRef(0)),
                ("tail".into(), ValueType::ListRef(0)),
            ],
        },
    ];
    let expanded = expand_record_schema(&records, 1).unwrap();
    assert_eq!(expanded.nodes, 6);
    assert_eq!(expanded.count, 4);
    assert_eq!(
        &expanded.fields[..expanded.count],
        &[
            ValueType::Bool,
            ValueType::Int,
            ValueType::StringRef,
            ValueType::ListRef(0),
        ]
    );

    let mut bounded = Vec::new();
    for index in 0..32 {
        bounded.push(RecordSchema {
            name: format!("R{index}"),
            fields: (0..8)
                .map(|field| (format!("f{field}"), ValueType::Int))
                .collect(),
        });
    }
    assert_eq!(expand_record_schema(&bounded, 0).unwrap().nodes, 9);
    bounded.push(RecordSchema {
        name: "Wide".into(),
        fields: (0..8)
            .map(|field| (format!("r{field}"), ValueType::RecordRef(0)))
            .collect(),
    });
    assert!(
        expand_record_schema(&bounded, 32)
            .unwrap_err()
            .contains("64 total nodes")
    );
}

#[test]
fn named_reply_type_compatibility_is_nominal_and_bounds_repeated_subtrees() {
    use wings_abi::{RecordSchema, SchemaSet, equivalent_types};
    let mut records = vec![RecordSchema {
        name: "Leaf".into(),
        fields: vec![("value".into(), ValueType::Int)],
    }];
    assert!(equivalent_types(
        SchemaSet::records_only(&records),
        ValueType::RecordRef(0),
        SchemaSet::records_only(&records),
        ValueType::RecordRef(0)
    ));
    let mut foreign = records.clone();
    foreign[0].name = "Other".into();
    assert!(!equivalent_types(
        SchemaSet::records_only(&records),
        ValueType::RecordRef(0),
        SchemaSet::records_only(&foreign),
        ValueType::RecordRef(0)
    ));
    for index in 1..32 {
        records.push(RecordSchema {
            name: format!("R{index}"),
            fields: vec![
                ("left".into(), ValueType::RecordRef(index - 1)),
                ("right".into(), ValueType::RecordRef(index - 1)),
            ],
        });
    }
    assert!(!equivalent_types(
        SchemaSet::records_only(&records),
        ValueType::RecordRef(31),
        SchemaSet::records_only(&records),
        ValueType::RecordRef(31)
    ));
}

#[test]
fn integers_accept_the_entire_signed_scalar_range() {
    for value in [i64::MIN, -1, 0, 1, i64::MAX] {
        assert!(ValueType::Int.accepts(value));
    }
}

#[test]
fn string_references_are_gc_roots_but_never_raw_scalar_values() {
    assert!(ValueType::StringRef.is_reference());
    for value in [i64::MIN, -1, 0, 1, i64::MAX] {
        assert!(!ValueType::StringRef.accepts(value));
    }
}

#[test]
fn booleans_accept_only_zero_and_one() {
    for value in [i64::MIN, -1, 0, 1, 2, i64::MAX] {
        assert_eq!(ValueType::Bool.accepts(value), matches!(value, 0 | 1));
    }
}

#[test]
fn unit_accepts_only_zero() {
    for value in [i64::MIN, -1, 0, 1, i64::MAX] {
        assert_eq!(ValueType::Unit.accepts(value), value == 0);
    }
}

#[test]
fn scalar_output_is_two_contiguous_c_integers() {
    assert_eq!(offset_of!(ScalarOutput, state), 0);
    assert_eq!(offset_of!(ScalarOutput, reply), 8);
    assert_eq!(size_of::<ScalarOutput>(), 16);
    assert_eq!(align_of::<ScalarOutput>(), align_of::<i64>());
    let output = ScalarOutput::default();
    assert_eq!((output.state, output.reply), (0, 0));
}

#[test]
fn control_context_layout_matches_the_native_codegen_contract() {
    // The scalar backend is restricted to these 64-bit hosts; offsets are used
    // directly by generated code, so field reordering must change this test.
    if host_target().is_err() {
        return;
    }
    assert_eq!(offset_of!(ScalarContext, control), 0);
    assert_eq!(offset_of!(ScalarContext, remaining_steps), 8);
    assert_eq!(offset_of!(ScalarContext, slice_remaining), 16);
    assert_eq!(offset_of!(ScalarContext, slow_path), 24);
    assert_eq!(offset_of!(ScalarContext, data), 32);
    assert_eq!(offset_of!(ScalarContext, stack_limit), 40);
    assert_eq!(offset_of!(ScalarContext, roots), 48);
    assert_eq!(offset_of!(ScalarContext, heap_call), 56);
    assert_eq!(offset_of!(ScalarContext, heap_data), 64);
    assert_eq!(offset_of!(ScalarContext, heap_slots), 72);
    assert_eq!(offset_of!(ScalarContext, heap_free_bits), 80);
    assert_eq!(offset_of!(ScalarContext, heap_capacity), 88);
    assert_eq!(offset_of!(ScalarContext, heap_free_hint), 92);
    assert_eq!(offset_of!(ScalarContext, heap_inline_allocs), 96);
    assert_eq!(offset_of!(ScalarContext, heap_inline_reuses), 100);
    assert_eq!(offset_of!(ScalarContext, heap_empty_list), 104);
    assert_eq!(offset_of!(ScalarContext, self_pid), 112);
    assert_eq!(offset_of!(ScalarContext, effect_call), 120);
    assert_eq!(offset_of!(ScalarContext, output), 128);
    assert_eq!(offset_of!(ScalarContext, fault_stack), 144);
    assert_eq!(offset_of!(wings_abi::FaultStack, depth), 0);
    assert_eq!(offset_of!(wings_abi::FaultStack, frames), 4);
    assert_eq!(size_of::<wings_abi::FaultStack>(), 132);
    assert_eq!(align_of::<wings_abi::FaultStack>(), 4);
    assert_eq!(size_of::<ScalarContext>(), 280);
    assert_eq!(align_of::<ScalarContext>(), 8);
    assert_eq!(size_of::<AtomicU32>(), 4);
    assert_eq!(wings_abi::CONTROL_CANCELLED, 1);
    assert_eq!(wings_abi::CONTROL_YIELD_REQUESTED, 2);
    assert_eq!(offset_of!(wings_abi::DirectScalarIo, output), 0);
    assert_eq!(offset_of!(wings_abi::DirectScalarIo, budget), 16);
    assert_eq!(offset_of!(wings_abi::DirectScalarIo, args_ptr), 24);
    assert_eq!(size_of::<wings_abi::DirectScalarIo>(), 32);
}

#[test]
fn fault_stack_returns_the_most_recent_ring_frames_innermost_first() {
    use wings_abi::{FaultStack, MAX_FAULT_FRAMES};
    let mut stack = FaultStack::default();
    assert_eq!(stack.frames().collect::<Vec<_>>(), Vec::<u32>::new());
    for id in 0..(MAX_FAULT_FRAMES as u32 + 3) {
        let slot = stack.depth as usize & (MAX_FAULT_FRAMES - 1);
        stack.frames[slot] = id;
        stack.depth += 1;
    }
    let frames: Vec<_> = stack.frames().collect();
    assert_eq!(frames.len(), MAX_FAULT_FRAMES);
    assert_eq!(frames[0], MAX_FAULT_FRAMES as u32 + 2);
    assert_eq!(frames[MAX_FAULT_FRAMES - 1], 3);
    stack.clear();
    assert_eq!(stack.frames().count(), 0);
}

#[test]
fn optional_slow_path_has_the_nullable_function_pointer_layout() {
    assert_eq!(size_of::<Option<ScalarSlowPath>>(), size_of::<usize>());
    assert_eq!(size_of::<ScalarEntry>(), size_of::<usize>());
    assert_eq!(size_of::<Option<HeapCall>>(), size_of::<usize>());
    assert_eq!(
        size_of::<Option<wings_abi::EffectCall>>(),
        size_of::<usize>()
    );
}

#[test]
fn process_effect_request_is_a_fixed_native_c_layout() {
    use wings_abi::EffectRequest;
    assert_eq!(offset_of!(EffectRequest, operation), 0);
    assert_eq!(offset_of!(EffectRequest, handler), 4);
    assert_eq!(offset_of!(EffectRequest, target), 8);
    assert_eq!(offset_of!(EffectRequest, arguments), 16);
    assert_eq!(offset_of!(EffectRequest, count), 24);
    assert_eq!(offset_of!(EffectRequest, context_count), 32);
    assert_eq!(offset_of!(EffectRequest, callback), 40);
    assert_eq!(offset_of!(EffectRequest, timeout_ms), 48);
    assert_eq!(offset_of!(EffectRequest, list_mask), 56);
    assert_eq!(offset_of!(EffectRequest, bytes_mask), 64);
    assert_eq!(offset_of!(EffectRequest, string_mask), 72);
    assert_eq!(size_of::<EffectRequest>(), 80);
}

#[test]
fn scalar_status_codes_and_version_remain_wire_compatible() {
    assert_eq!(SCALAR_ABI_VERSION, 54);
    assert_eq!(wings_abi::HEAP_SLOT_INT_SLICE_LEN_OFFSET, 8);
    assert_eq!(wings_abi::HEAP_SLOT_INT_SLICE_START_OFFSET, 12);
    assert_eq!(wings_abi::HEAP_SLOT_EXTRA_KIND_OFFSET, 16);
    assert_eq!(wings_abi::HEAP_SLOT_EXTRA_NONE, 0);
    assert_eq!(wings_abi::HEAP_SLOT_EXTRA_BUFFER, 2);
    assert_eq!(wings_abi::HEAP_STDLIB_BASE, 0x100);
    assert_eq!(wings_abi::HEAP_INT_SLICE_AT, 63);
    assert_eq!(wings_abi::HEAP_SLOT_UNIQUE_OFFSET, 31);
    assert_eq!(wings_abi::HEAP_SLOT_BYTES, 32);
    assert_eq!(wings_abi::HEAP_SLOT_SHIFT, 5);
    assert_eq!(wings_abi::HEAP_SLOT_STRING_BYTE_LEN_OFFSET, 8);
    assert_eq!(wings_abi::HEAP_SLOT_STRING_CHAR_LEN_OFFSET, 12);
    assert_eq!(wings_abi::MAX_RECORD_REPLY_NODES, 64);
    assert_eq!(wings_abi::HEAP_STRING_LITERAL, 18);
    assert_eq!(wings_abi::HEAP_EQUAL_STRINGS, 21);
    assert_eq!(wings_abi::HEAP_STRING_AT, 22);
    assert_eq!(wings_abi::HEAP_STRING_SLICE, 23);
    assert_eq!(wings_abi::HEAP_INT_TO_STRING, 24);
    assert_eq!(wings_abi::HEAP_BOOL_TO_STRING, 25);
    assert_eq!(wings_abi::HEAP_BYTES_LITERAL, 26);
    assert_eq!(wings_abi::HEAP_FORMAT_STRING, 27);
    assert_eq!(wings_abi::HEAP_FAIL_MESSAGE, 28);
    assert_eq!(wings_abi::MAX_FAULT_MESSAGE_BYTES, 256);
    assert_eq!(wings_abi::MAX_FORMAT_PIECES, 16);
    assert_eq!(STATUS_OK, 0);
    assert_eq!(STATUS_OVERFLOW, 1);
    assert_eq!(STATUS_DIVISION_BY_ZERO, 2);
    assert_eq!(STATUS_CANCELLED, 3);
    assert_eq!(STATUS_BUDGET_EXHAUSTED, 4);
    assert_eq!(STATUS_INVALID_CONTROL, 5);
    assert_eq!(STATUS_STACK_EXHAUSTED, 6);
    assert_eq!(STATUS_HEAP_EXHAUSTED, 7);
    assert_eq!(STATUS_INVALID_ROOT, 8);
    assert_eq!(wings_abi::STATUS_EMPTY_LIST, 9);
    assert_eq!(wings_abi::STATUS_SEND_REJECTED, 10);
    assert_eq!(wings_abi::STATUS_SPAWN_REJECTED, 11);
    assert_eq!(wings_abi::STATUS_REQUEST_REJECTED, 12);
    assert_eq!(wings_abi::STATUS_INVALID_BYTES, 13);
    assert_eq!(wings_abi::STATUS_REPLY_REJECTED, 14);
    assert_eq!(wings_abi::STATUS_INVALID_STRING, 15);
    assert_eq!(wings_abi::STATUS_INVALID_STRING_INDEX, 16);
    assert_eq!(wings_abi::STATUS_HOSTCALL_REJECTED, 17);
    assert_eq!(wings_abi::STATUS_FAILED, 18);
    assert_eq!(
        [
            wings_abi::HEAP_STRING_FROM_BYTES,
            wings_abi::HEAP_STRING_BYTES,
            wings_abi::HEAP_STRING_LEN,
            wings_abi::HEAP_CONCAT_STRINGS,
        ],
        [14, 15, 16, 17]
    );
    assert_eq!(
        [
            wings_abi::HEAP_JSON_PARSE,
            wings_abi::HEAP_JSON_NULL,
            wings_abi::HEAP_JSON_BOOL,
            wings_abi::HEAP_JSON_INT,
            wings_abi::HEAP_JSON_FLOAT,
            wings_abi::HEAP_JSON_STR,
            wings_abi::HEAP_JSON_RENDER,
            wings_abi::HEAP_JSON_ARRAY,
            wings_abi::HEAP_JSON_OBJECT,
            wings_abi::HEAP_JSON_GET,
            wings_abi::HEAP_JSON_AT,
            wings_abi::HEAP_JSON_AS_STR,
            wings_abi::HEAP_JSON_AS_INT,
            wings_abi::HEAP_JSON_AS_FLOAT,
            wings_abi::HEAP_JSON_AS_BOOL,
            wings_abi::HEAP_JSON_LEN,
            wings_abi::HEAP_JSON_KIND,
            wings_abi::HEAP_JSON_SET,
            wings_abi::HEAP_JSON_PUSH,
            wings_abi::HEAP_JSON_KEYS,
        ],
        [
            43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62
        ]
    );
    assert_eq!(wings_abi::HEAP_JSON_SCALAR, 68);
    assert!(ValueType::JsonRef.is_reference());
    for value in [0, 1, -1, i64::MIN, i64::MAX] {
        assert!(!ValueType::JsonRef.accepts(value));
    }
    assert_eq!(DEFAULT_MAX_STEPS, 1_000_000);
}

#[test]
fn bytes_have_no_scalar_encoding_and_operations_extend_without_layout_changes() {
    assert!(ValueType::BytesRef.is_reference());
    for value in [0, 1, -1, i64::MIN, i64::MAX] {
        assert!(!ValueType::BytesRef.accepts(value));
    }
    assert_eq!(
        [
            wings_abi::HEAP_FILL_BYTES,
            wings_abi::HEAP_BYTES_LEN,
            wings_abi::HEAP_BYTE_AT,
            wings_abi::HEAP_REPLACE_BYTE,
            wings_abi::HEAP_READ_I64_BE,
            wings_abi::HEAP_REPLACE_I64_BE
        ],
        [8, 9, 10, 11, 12, 13]
    );
}

#[test]
fn references_have_no_scalar_encoding_and_shadow_frames_are_native_c_layout() {
    for value in [0, 1, -1, i64::MIN, i64::MAX] {
        assert!(!ValueType::ListRef(0).accepts(value));
        assert!(!ValueType::Pid.accepts(value));
        assert!(!ValueType::RequestId.accepts(value));
    }
    assert_eq!(offset_of!(ShadowFrame, previous), 0);
    assert_eq!(offset_of!(ShadowFrame, slots), size_of::<usize>());
    assert_eq!(offset_of!(ShadowFrame, count), 2 * size_of::<usize>());
    assert_eq!(size_of::<ShadowFrame>(), 3 * size_of::<usize>());
}

#[test]
fn local_request_collections_validate_and_boundary_checks_are_transitive() {
    use wings_abi::{MapSchema, SchemaSet, contains_request_id, validate_schemas};
    let maps = [MapSchema {
        key: ValueType::Int,
        value: ValueType::RequestId,
    }];
    validate_schemas(SchemaSet::new(&[], &[ValueType::RequestId], &maps)).unwrap();
    let maps = [MapSchema {
        key: ValueType::Int,
        value: ValueType::ListRef(0),
    }];
    validate_schemas(SchemaSet::new(&[], &[ValueType::RequestId], &maps)).unwrap();
    let lists = [ValueType::RequestId];
    assert!(contains_request_id(
        ValueType::ListRef(0),
        SchemaSet::new(&[], &lists, &[]),
    ));
    assert!(contains_request_id(
        ValueType::MapRef(0),
        SchemaSet::new(
            &[],
            &[],
            &[MapSchema {
                key: ValueType::Int,
                value: ValueType::RequestId,
            }],
        ),
    ));
    assert!(contains_request_id(
        ValueType::MapRef(0),
        SchemaSet::new(
            &[],
            &lists,
            &[MapSchema {
                key: ValueType::Int,
                value: ValueType::ListRef(0),
            }],
        ),
    ));
    assert!(!contains_request_id(
        ValueType::ListRef(0),
        SchemaSet::new(&[], &[ValueType::Int], &[]),
    ));
    assert!(!contains_request_id(
        ValueType::Int,
        SchemaSet::new(&[], &lists, &maps),
    ));
}

#[test]
fn host_target_only_accepts_the_supported_platforms() {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => assert_eq!(host_target().unwrap(), "aarch64-apple-darwin"),
        ("linux", "x86_64") if cfg!(target_env = "gnu") => {
            assert_eq!(host_target().unwrap(), "x86_64-unknown-linux-gnu");
        }
        ("linux", "aarch64") if cfg!(target_env = "gnu") => {
            assert_eq!(host_target().unwrap(), "aarch64-unknown-linux-gnu");
        }
        _ => assert!(host_target().unwrap_err().contains("requires")),
    }
}

#[test]
fn typed_abi_codes_preserve_discriminants_and_reject_unknown_or_illegal_flags() {
    use wings_abi::{
        DecodedEffectOp, DecodedHeapOp, EFFECT_TRY_FLAG, EffectOp, HEAP_FLOAT_TO_STRING,
        HEAP_OP_INPLACE_FLAG, HEAP_STDLIB_BASE, HeapOp, InvalidEffectOp, InvalidHeapOp,
        InvalidStatusCode, STATUS_TIMEOUT, StatusCode,
    };

    // StatusCode: 0..=19 round-trip and unknown values fail closed.
    for raw in 0..=19u32 {
        let code = StatusCode::try_from(raw).expect("valid status code");
        assert_eq!(code.as_u32(), raw);
        assert_eq!(u32::from(code), raw);
    }
    assert_eq!(StatusCode::Timeout.as_u32(), STATUS_TIMEOUT);
    for invalid in [20, 21, 255, u32::MAX] {
        assert_eq!(
            StatusCode::try_from(invalid),
            Err(InvalidStatusCode(invalid))
        );
    }

    // EffectOp & DecodedEffectOp: 0..=24 round-trip, flag validation, and unknowns.
    for raw in 0..=24u32 {
        let op = EffectOp::try_from(raw).expect("valid effect op");
        assert_eq!(op.as_u32(), raw);
        let plain = DecodedEffectOp::try_from(raw).expect("plain effect");
        assert_eq!(plain, DecodedEffectOp::plain(op));
        assert_eq!(plain.encode(), raw);

        let flagged = raw | EFFECT_TRY_FLAG;
        if op.supports_try() {
            let decoded = DecodedEffectOp::try_from(flagged).expect("try effect");
            assert_eq!(decoded, DecodedEffectOp { op, is_try: true });
            assert_eq!(decoded.encode(), flagged);
        } else {
            assert_eq!(
                DecodedEffectOp::try_from(flagged),
                Err(InvalidEffectOp::UnsupportedTryFlag { op, raw: flagged })
            );
            assert!(DecodedEffectOp::new(op, true).is_err());
        }
    }
    for invalid in [25, 25 | EFFECT_TRY_FLAG, 0x100, u32::MAX] {
        assert_eq!(
            DecodedEffectOp::try_from(invalid),
            Err(InvalidEffectOp::UnknownOpcode(invalid))
        );
    }

    // HeapOp & DecodedHeapOp: 2..=68 round-trip (preserving FloatToString = 42),
    // reserved 0/1 and out-of-range < HEAP_STDLIB_BASE fail closed, inplace flag
    // restricted to FBIP ops, and HEAP_STDLIB_BASE extension range decodes cleanly.
    assert_eq!(HeapOp::FloatToString.as_u32(), 42);
    assert_eq!(HEAP_FLOAT_TO_STRING, 42);
    for invalid in [
        0,
        1,
        69,
        0xFF,
        HEAP_OP_INPLACE_FLAG,
        1 | HEAP_OP_INPLACE_FLAG,
        69 | HEAP_OP_INPLACE_FLAG,
    ] {
        assert_eq!(
            DecodedHeapOp::try_from(invalid),
            Err(InvalidHeapOp::UnknownOpcode(invalid))
        );
    }
    for raw in 2..=68u32 {
        let op = HeapOp::try_from(raw).expect("valid heap op");
        assert_eq!(op.as_u32(), raw);
        let plain = DecodedHeapOp::try_from(raw).expect("plain heap op");
        assert_eq!(plain, DecodedHeapOp::BuiltIn { op, inplace: false });
        assert_eq!(plain.encode(), raw);

        let flagged = raw | HEAP_OP_INPLACE_FLAG;
        if op.supports_inplace() {
            let decoded = DecodedHeapOp::try_from(flagged).expect("inplace heap op");
            assert_eq!(decoded, DecodedHeapOp::BuiltIn { op, inplace: true });
            assert_eq!(decoded.encode(), flagged);
        } else {
            assert_eq!(
                DecodedHeapOp::try_from(flagged),
                Err(InvalidHeapOp::UnsupportedInplaceFlag { op, raw: flagged })
            );
        }
    }
    for id in [0u32, 1, 17, 1024] {
        let raw = HEAP_STDLIB_BASE + id;
        let decoded = DecodedHeapOp::try_from(raw).expect("stdlib heap op");
        assert_eq!(decoded, DecodedHeapOp::Stdlib(id));
        assert_eq!(decoded.encode(), raw);
        assert_eq!(
            DecodedHeapOp::try_from(raw | HEAP_OP_INPLACE_FLAG),
            Err(InvalidHeapOp::InplaceOnStdlib(raw | HEAP_OP_INPLACE_FLAG))
        );
    }
    assert_eq!(
        DecodedHeapOp::try_from(u32::MAX),
        Err(InvalidHeapOp::InplaceOnStdlib(u32::MAX))
    );
}
