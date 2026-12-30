//! Coverage for the AOT heap typed-value transfer matrix.

use super::*;
use crate::message_values::{TypedBuffer, TypedValue};
use std::sync::atomic::AtomicU32;
use wings_abi::{MAX_LIST_DEPTH, RecordSchema, SchemaSet, ValueType};

fn shared_fixture_with(
    records: &[RecordSchema],
    list_schemas: &[ValueType],
    capacity: usize,
) -> (ResourceAccount, Box<AotHeap>) {
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let shared =
        crate::aot_heap::SharedAotLayouts::build(SchemaSet::new(records, list_schemas, &[]))
            .unwrap();
    (
        runtime,
        AotHeap::new_with_shared_layouts(&account, capacity, &shared).unwrap(),
    )
}

fn shared_fixture(
    records: &[RecordSchema],
    list_schemas: &[ValueType],
) -> (ResourceAccount, Box<AotHeap>) {
    shared_fixture_with(records, list_schemas, 64)
}

#[test]
fn typed_scalar_import_matrix_accepts_and_rejects_each_variant() {
    let (runtime, mut heap) = shared_fixture(&[], &[]);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;

    let accepted: [(ValueType, TypedValue, i64); 11] = [
        (ValueType::Int, TypedValue::Int(5), 5),
        (ValueType::Float, TypedValue::Int(-3), -3),
        (ValueType::Bool, TypedValue::Bool(true), 1),
        (ValueType::Bool, TypedValue::Bool(false), 0),
        (ValueType::Bool, TypedValue::Int(1), 1),
        (ValueType::Bool, TypedValue::Int(0), 0),
        (ValueType::Unit, TypedValue::Unit, 0),
        (ValueType::Unit, TypedValue::Int(0), 0),
        (ValueType::Pid, TypedValue::Pid(7), 7),
        (ValueType::Pid, TypedValue::Int(7), 7),
        (ValueType::Int, TypedValue::Int(i64::MIN), i64::MIN),
    ];
    for (ty, value, expected) in accepted {
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
            unsafe { typed_transfer::import_typed_value(&mut context, &value, ty, 0) },
            Ok(expected),
            "{ty:?} {value:?}"
        );
    }

    let rejected = [
        (ValueType::Bool, TypedValue::Int(2)),
        (ValueType::Unit, TypedValue::Int(1)),
        (ValueType::Pid, TypedValue::Pid(-1)),
        (ValueType::Pid, TypedValue::Int(-1)),
        (ValueType::Int, TypedValue::Bool(true)),
        (ValueType::Int, TypedValue::Unit),
        (ValueType::StringRef, TypedValue::Int(1)),
        (ValueType::BytesRef, TypedValue::Bool(true)),
    ];
    for (ty, value) in rejected {
        assert_eq!(
            // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
            unsafe { typed_transfer::import_typed_value(&mut context, &value, ty, 0) },
            Err(STATUS_INVALID_CONTROL),
            "{ty:?} {value:?}"
        );
    }

    assert_eq!(
        // SAFETY: `context` is bound to `heap` with live `flag`; depth overflow fails cleanly.
        unsafe {
            typed_transfer::import_typed_value(
                &mut context,
                &TypedValue::Int(1),
                ValueType::Int,
                MAX_LIST_DEPTH + 1,
            )
        },
        Err(STATUS_INVALID_CONTROL)
    );

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn typed_buffer_imports_cover_owned_shared_and_mismatched_forms() {
    let (runtime, mut heap) = shared_fixture(&[], &[]);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;

    let owned_bytes = TypedValue::Buffer(TypedBuffer::Bytes(vec![1, 2, 3]));
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let encoded = unsafe {
        typed_transfer::import_typed_value(&mut context, &owned_bytes, ValueType::BytesRef, 0)
    }
    .unwrap();
    assert!(encoded > 0);
    let owned_string = TypedValue::Buffer(TypedBuffer::String("hi".into()));
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let encoded = unsafe {
        typed_transfer::import_typed_value(&mut context, &owned_string, ValueType::StringRef, 0)
    }
    .unwrap();
    assert!(encoded > 0);
    let shared_bytes = TypedValue::Buffer(TypedBuffer::Shared(
        crate::heap::SharedBytes::from_slice(&[9u8, 8]),
        None,
    ));
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let encoded = unsafe {
        typed_transfer::import_typed_value(&mut context, &shared_bytes, ValueType::BytesRef, 0)
    }
    .unwrap();
    assert!(encoded > 0);
    let shared_string = TypedValue::Buffer(TypedBuffer::Shared(
        crate::heap::SharedBytes::from_slice(b"ab"),
        Some(2),
    ));
    // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
    let encoded = unsafe {
        typed_transfer::import_typed_value(&mut context, &shared_string, ValueType::StringRef, 0)
    }
    .unwrap();
    assert!(encoded > 0);

    let mismatched = [
        (ValueType::StringRef, owned_bytes.clone()),
        (ValueType::BytesRef, owned_string.clone()),
        (ValueType::StringRef, shared_bytes.clone()),
        (ValueType::BytesRef, shared_string.clone()),
    ];
    for (ty, value) in mismatched {
        assert_eq!(
            // SAFETY: `context` is bound to `heap`; mismatched buffer tags fail validation.
            unsafe { typed_transfer::import_typed_value(&mut context, &value, ty, 0) },
            Err(STATUS_INVALID_CONTROL)
        );
    }

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn typed_list_import_export_round_trips_scalar_and_reference_elements() {
    let records = [RecordSchema {
        name: "Item".into(),
        fields: vec![("value".into(), ValueType::Int)],
    }];
    let list_schemas = [
        ValueType::StringRef,
        ValueType::Int,
        ValueType::RecordRef(0),
    ];
    let (runtime, mut heap) = shared_fixture(&records, &list_schemas);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;

    let round_trip =
        |context: &mut ScalarContext, value: &TypedValue, ty: ValueType| -> TypedValue {
            // SAFETY: `context` is bound to `heap` with live `flag` and null roots.
            let encoded =
                unsafe { typed_transfer::import_typed_value(context, value, ty, 0) }.unwrap();
            // SAFETY: `context` is bound to `heap` and `encoded` is a freshly imported list root.
            unsafe { export_typed_list_root(context, encoded, STATUS_INVALID_ROOT) }.unwrap()
        };

    assert_eq!(
        round_trip(
            &mut context,
            &TypedValue::IntList(vec![1, 2, 3]),
            ValueType::ListRef(1)
        ),
        TypedValue::IntList(vec![1, 2, 3])
    );
    assert_eq!(
        round_trip(
            &mut context,
            &TypedValue::IntList(vec![-7]),
            ValueType::ListRef(1)
        ),
        TypedValue::IntList(vec![-7])
    );
    assert_eq!(
        round_trip(
            &mut context,
            &TypedValue::IntList(vec![]),
            ValueType::ListRef(0)
        ),
        TypedValue::IntList(vec![])
    );
    assert_eq!(
        round_trip(
            &mut context,
            &TypedValue::List(vec![TypedValue::Int(4), TypedValue::Int(5)]),
            ValueType::ListRef(1)
        ),
        TypedValue::IntList(vec![4, 5])
    );
    assert_eq!(
        round_trip(
            &mut context,
            &TypedValue::List(vec![TypedValue::Buffer(TypedBuffer::String("x".into()))]),
            ValueType::ListRef(0)
        ),
        TypedValue::List(vec![TypedValue::Buffer(TypedBuffer::String("x".into()))])
    );
    assert_eq!(
        round_trip(
            &mut context,
            &TypedValue::List(vec![TypedValue::Record(vec![TypedValue::Int(8)])]),
            ValueType::ListRef(2)
        ),
        TypedValue::List(vec![TypedValue::Record(vec![TypedValue::Int(8)])])
    );

    assert_eq!(
        // SAFETY: `context` is bound to `heap`; mismatched element schema fails validation.
        unsafe {
            typed_transfer::import_typed_value(
                &mut context,
                &TypedValue::IntList(vec![1]),
                ValueType::ListRef(0),
                0,
            )
        },
        Err(STATUS_INVALID_CONTROL)
    );
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; out-of-range schema index fails validation.
        unsafe {
            typed_transfer::import_typed_value(
                &mut context,
                &TypedValue::IntList(vec![1]),
                ValueType::ListRef(9),
                0,
            )
        },
        Err(STATUS_INVALID_ROOT)
    );

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn typed_record_import_export_covers_scalar_and_reference_fields() {
    let records = [
        RecordSchema {
            name: "Point".into(),
            fields: vec![
                ("x".into(), ValueType::Int),
                ("flag".into(), ValueType::Bool),
                ("name".into(), ValueType::StringRef),
            ],
        },
        RecordSchema {
            name: "Unit".into(),
            fields: vec![("value".into(), ValueType::Unit)],
        },
    ];
    let list_schemas = [ValueType::RecordRef(0), ValueType::RecordRef(1)];
    let (runtime, mut heap) = shared_fixture(&records, &list_schemas);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;

    let point = TypedValue::Record(vec![
        TypedValue::Int(3),
        TypedValue::Bool(true),
        TypedValue::Buffer(TypedBuffer::String("hi".into())),
    ]);
    assert!(
        // SAFETY: `context` is bound to `heap` with matching `Point` record schema.
        unsafe {
            typed_transfer::import_typed_value(&mut context, &point, ValueType::RecordRef(0), 0)
        }
        .is_ok()
    );

    // A typed list whose element is a named record exercises the record export path.
    let list = TypedValue::List(vec![point.clone(), point.clone()]);
    // SAFETY: `context` is bound to `heap` with matching typed list schema 0.
    let encoded = unsafe {
        typed_transfer::import_typed_value(&mut context, &list, ValueType::ListRef(0), 0)
    }
    .unwrap();
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `encoded` is a live typed list root.
        unsafe { export_typed_list_root(&mut context, encoded, STATUS_INVALID_ROOT) }.unwrap(),
        list
    );

    let unit = TypedValue::Record(vec![TypedValue::Unit]);
    let unit_list = TypedValue::List(vec![unit.clone()]);
    // SAFETY: `context` is bound to `heap` with matching typed list schema 1.
    let encoded = unsafe {
        typed_transfer::import_typed_value(&mut context, &unit_list, ValueType::ListRef(1), 0)
    }
    .unwrap();
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `encoded` is a live typed list root.
        unsafe { export_typed_list_root(&mut context, encoded, STATUS_INVALID_ROOT) }.unwrap(),
        unit_list
    );

    assert_eq!(
        // SAFETY: `context` is bound to `heap`; field count mismatch fails validation.
        unsafe {
            typed_transfer::import_typed_value(
                &mut context,
                &TypedValue::Record(vec![TypedValue::Int(1)]),
                ValueType::RecordRef(0),
                0,
            )
        },
        Err(STATUS_INVALID_CONTROL)
    );
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; out-of-range record schema fails validation.
        unsafe {
            typed_transfer::import_typed_value(
                &mut context,
                &TypedValue::Record(vec![TypedValue::Int(1)]),
                ValueType::RecordRef(9),
                0,
            )
        },
        Err(STATUS_INVALID_ROOT)
    );

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn single_shared_int_list_and_bytes_import_into_arguments() {
    let (runtime, mut heap) = shared_fixture(&[], &[]);
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;

    let mut buffer = Vec::new();
    for value in [4i64, 5, 6] {
        buffer.extend_from_slice(&value.to_ne_bytes());
    }
    let shared = crate::message_values::SharedIntList {
        data: crate::heap::SharedBytes::from_exact_vec(buffer),
        start: 0,
        len: 3,
        arg_index: 1,
    };
    let mut arguments = [0i64; 2];
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; `arguments` has slot 1 matching `shared.arg_index`.
        unsafe {
            crate::aot_heap::import_single_shared_int_list(&mut context, &mut arguments, &shared)
        },
        Ok(())
    );
    assert_ne!(arguments[1], 0);
    assert_eq!(
        // SAFETY: `context` is bound to `heap` and `arguments[1]` holds a live shared int list.
        unsafe { export_typed_list_root(&mut context, arguments[1], STATUS_INVALID_ROOT) }.unwrap(),
        TypedValue::IntList(vec![4, 5, 6])
    );
    let mut short = [0i64; 1];
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; out-of-range `arg_index` fails validation.
        unsafe {
            crate::aot_heap::import_single_shared_int_list(&mut context, &mut short, &shared)
        },
        Err(STATUS_INVALID_CONTROL)
    );

    let payload = crate::scheduler::SingleSharedBytes {
        mask: 1,
        string_mask: 0,
        shared_mask: 1,
        shared: crate::heap::SharedBytes::from_slice(b"abc"),
        char_len: None,
        _charge: None,
    };
    let mut arguments = [0i64; 1];
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; `arguments` has slot 0 matching `payload.mask`.
        unsafe {
            crate::aot_heap::import_single_shared_bytes(&mut context, &mut arguments, &payload)
        },
        Ok(())
    );
    let reference = heap.heap.import_reference(arguments[0] as u64).unwrap();
    assert_eq!(heap.heap.bytes(reference).unwrap(), b"abc");

    let string_payload = crate::scheduler::SingleSharedBytes {
        mask: 1,
        string_mask: 1,
        shared_mask: 1,
        shared: crate::heap::SharedBytes::from_slice(b"hi"),
        char_len: Some(2),
        _charge: None,
    };
    let mut arguments = [0i64; 1];
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap`; `string_payload` matches `arguments[0]`.
        unsafe {
            crate::aot_heap::import_single_shared_bytes(
                &mut context,
                &mut arguments,
                &string_payload,
            )
        },
        Ok(())
    );
    let reference = heap.heap.import_reference(arguments[0] as u64).unwrap();
    assert_eq!(heap.heap.string_bytes(reference).unwrap(), b"hi");

    let empty_string_payload = crate::scheduler::SingleSharedBytes {
        mask: 1,
        string_mask: 1,
        shared_mask: 0,
        shared: crate::heap::SharedBytes::from_slice(b""),
        char_len: Some(0),
        _charge: None,
    };
    let mut arguments = [0i64; 1];
    rebind_heap(&mut context, &mut heap);
    assert_eq!(
        // SAFETY: `context` is freshly bound to `heap`; `empty_string_payload` matches `arguments[0]`.
        unsafe {
            crate::aot_heap::import_single_shared_bytes(
                &mut context,
                &mut arguments,
                &empty_string_payload,
            )
        },
        Ok(())
    );

    let mut empty_arguments: [i64; 0] = [];
    assert_eq!(
        // SAFETY: `context` is bound to `heap`; missing argument slot fails validation.
        unsafe {
            crate::aot_heap::import_single_shared_bytes(
                &mut context,
                &mut empty_arguments,
                &payload,
            )
        },
        Err(STATUS_INVALID_CONTROL)
    );

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn typed_map_import_export_round_trips_scalar_and_nested_record_entries() {
    let records = [RecordSchema {
        name: "Entry".into(),
        fields: vec![
            ("score".into(), ValueType::Int),
            ("tag".into(), ValueType::StringRef),
        ],
    }];
    let map_schemas = [
        wings_abi::MapSchema {
            key: ValueType::StringRef,
            value: ValueType::RecordRef(0),
        },
        wings_abi::MapSchema {
            key: ValueType::Int,
            value: ValueType::Int,
        },
    ];
    let limits = Resources {
        bytes: 1 << 20,
        ..Resources::default()
    };
    let runtime = ResourceAccount::runtime(limits);
    let tenant = runtime.tenant(limits).unwrap();
    let account = tenant.process(limits).unwrap();
    let schemas = SchemaSet::new(&records, &[], &map_schemas);
    let shared = crate::aot_heap::SharedAotLayouts::build(schemas).unwrap();
    let mut heap = AotHeap::new_with_shared_layouts(&account, 64, &shared).unwrap();
    let flag = AtomicU32::new(0);
    let mut context = context(&mut heap, &flag);
    context.slice_remaining = 4096;

    let entry_a = TypedValue::Record(vec![
        TypedValue::Int(10),
        TypedValue::Buffer(TypedBuffer::String("alpha".into())),
    ]);
    let entry_b = TypedValue::Record(vec![
        TypedValue::Int(20),
        TypedValue::Buffer(TypedBuffer::String("beta".into())),
    ]);
    let input = TypedValue::Map(vec![
        (TypedValue::Buffer(TypedBuffer::String("a".into())), entry_a),
        (TypedValue::Buffer(TypedBuffer::String("b".into())), entry_b),
    ]);
    let mut nodes = 0;
    let mut bytes = 0;
    assert!(
        input
            .validate_against(ValueType::MapRef(0), schemas, 0, &mut nodes, &mut bytes)
            .is_ok()
    );
    // SAFETY: `context` is bound to `heap` with validated `input` matching `MapRef(0)`.
    let encoded = unsafe {
        typed_transfer::import_typed_value(&mut context, &input, ValueType::MapRef(0), 0)
    }
    .unwrap();
    // SAFETY: `context` is bound to `heap` and `encoded` is a live typed map root.
    let exported = unsafe {
        crate::aot_heap::export_typed_map_root(&mut context, encoded, STATUS_INVALID_ROOT)
    }
    .unwrap();
    let TypedValue::Map(mut got) = exported else {
        panic!("expected map");
    };
    assert_eq!(got.len(), 2);
    got.sort_by_key(|(k, _)| match k {
        TypedValue::Buffer(TypedBuffer::String(s)) => s.clone(),
        _ => String::new(),
    });
    assert_eq!(TypedValue::Map(got), input);

    let int_map = TypedValue::Map(vec![
        (TypedValue::Int(1), TypedValue::Int(100)),
        (TypedValue::Int(2), TypedValue::Int(200)),
    ]);
    // SAFETY: `context` is bound to `heap` with `int_map` matching `MapRef(1)`.
    let enc2 = unsafe {
        typed_transfer::import_typed_value(&mut context, &int_map, ValueType::MapRef(1), 0)
    }
    .unwrap();
    // SAFETY: `context` is bound to `heap` and `enc2` is a live typed map root.
    let exp2 =
        unsafe { crate::aot_heap::export_typed_map_root(&mut context, enc2, STATUS_INVALID_ROOT) }
            .unwrap();
    let TypedValue::Map(mut got2) = exp2 else {
        panic!("expected int map");
    };
    got2.sort_by_key(|(k, _)| match k {
        TypedValue::Int(v) => *v,
        _ => 0,
    });
    assert_eq!(TypedValue::Map(got2), int_map);

    drop(heap);
    assert_eq!(runtime.used(), Resources::default());
}

#[test]
fn nested_shared_int_list_promotes_shares_copies_short_and_survives_sender_drop() {
    let list_schemas = [ValueType::Int, ValueType::ListRef(0)];
    let (runtime_s, mut sender) = shared_fixture_with(&[], &list_schemas, 256);
    let (runtime_r, mut receiver) = shared_fixture_with(&[], &list_schemas, 256);
    let flag = AtomicU32::new(0);
    let mut s_ctx = context(&mut sender, &flag);
    s_ctx.slice_remaining = 8192;

    // 1. Long nested `[int]` promotes on first export and shares the exact same Arc on repeat.
    let long_vals: Vec<i64> = (0..64).collect();
    let short_vals: Vec<i64> = vec![1, 2, 3];
    let nested_input = TypedValue::List(vec![
        TypedValue::IntList(long_vals.clone()),
        TypedValue::IntList(short_vals.clone()),
    ]);
    // SAFETY: `s_ctx` is bound to `sender` with valid `flag` and null roots.
    let s_encoded = unsafe {
        typed_transfer::import_typed_value(&mut s_ctx, &nested_input, ValueType::ListRef(1), 0)
    }
    .unwrap();

    // SAFETY: `s_ctx` is bound to `sender` and `s_encoded` is a live nested list root.
    let first_export =
        unsafe { export_typed_list_root(&mut s_ctx, s_encoded, STATUS_INVALID_ROOT) }.unwrap();
    // SAFETY: `s_ctx` is bound to `sender` and `s_encoded` remains live across exports.
    let second_export =
        unsafe { export_typed_list_root(&mut s_ctx, s_encoded, STATUS_INVALID_ROOT) }.unwrap();

    let TypedValue::List(first_items) = &first_export else {
        panic!("expected outer list");
    };
    let TypedValue::List(second_items) = &second_export else {
        panic!("expected outer list");
    };
    let TypedValue::SharedIntList(first_shared) = &first_items[0] else {
        panic!("expected long nested list to share");
    };
    let TypedValue::SharedIntList(second_shared) = &second_items[0] else {
        panic!("expected repeat export to reuse shared backing");
    };
    assert!(first_shared.data.ptr_eq(&second_shared.data));
    assert!(matches!(&first_items[1], TypedValue::IntList(v) if v == &short_vals));

    // 2. Drop sender completely before receiver imports and reads the shared slice.
    drop(sender);
    assert_eq!(runtime_s.used(), Resources::default());

    let mut r_ctx = context(&mut receiver, &flag);
    r_ctx.slice_remaining = 8192;
    // SAFETY: `r_ctx` is bound to `receiver` with valid `flag` and null roots.
    let r_encoded = unsafe {
        typed_transfer::import_typed_value(&mut r_ctx, &second_export, ValueType::ListRef(1), 0)
    }
    .unwrap();
    // SAFETY: `r_ctx` is bound to `receiver` and `r_encoded` is a live nested list root.
    let r_exported =
        unsafe { export_typed_list_root(&mut r_ctx, r_encoded, STATUS_INVALID_ROOT) }.unwrap();
    assert_eq!(r_exported, nested_input);

    // 3. Small tail view (< half of backing) copies into IntList instead of pinning backing.
    let small_tail = TypedValue::SharedIntList(crate::message_values::SharedIntSlice {
        data: first_shared.data.clone(),
        start: 48,
        len: 16,
    });
    // SAFETY: `r_ctx` is bound to `receiver` with valid `flag` and null roots.
    let r_tail = unsafe {
        typed_transfer::import_typed_value(&mut r_ctx, &small_tail, ValueType::ListRef(0), 0)
    }
    .unwrap();
    // SAFETY: `r_ctx` is bound to `receiver` and `r_tail` is a live list root.
    let tail_exported =
        unsafe { export_typed_list_root(&mut r_ctx, r_tail, STATUS_INVALID_ROOT) }.unwrap();
    assert!(matches!(tail_exported, TypedValue::IntList(ref v) if v.len() == 16 && v[0] == 48));

    drop(receiver);
    drop((
        first_export,
        second_export,
        r_exported,
        small_tail,
        tail_exported,
    ));
    assert_eq!(runtime_r.used(), Resources::default());
}
