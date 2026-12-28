use std::sync::Arc;

use wings_abi::{MAX_LIST_DEPTH, MapSchema, RecordSchema, SchemaSet, ValueType};

use super::MAX_MESSAGE_BYTES;
use super::typed_list::{
    MAX_TYPED_LIST_NODES, SharedIntSlice, TypedBuffer, TypedListPayload, TypedListReply, TypedValue,
};
use crate::{ResourceAccount, Resources};

fn budget(bytes: u64) -> Resources {
    Resources {
        bytes,
        ..Resources::default()
    }
}

fn new_account(bytes: u64) -> ResourceAccount {
    ResourceAccount::runtime(budget(bytes))
        .tenant(budget(bytes))
        .unwrap()
        .process(budget(bytes))
        .unwrap()
}

fn check(
    value: &TypedValue,
    ty: ValueType,
    list_schemas: &[ValueType],
) -> Result<(), &'static str> {
    let mut nodes = 0;
    let mut total = 0;
    value.validate_against(
        ty,
        SchemaSet::new(&[], list_schemas, &[]),
        0,
        &mut nodes,
        &mut total,
    )
}

fn check_records(
    value: &TypedValue,
    ty: ValueType,
    records: &[RecordSchema],
) -> Result<(), &'static str> {
    let mut nodes = 0;
    let mut total = 0;
    value.validate_against(
        ty,
        SchemaSet::records_only(records),
        0,
        &mut nodes,
        &mut total,
    )
}

#[test]
fn typed_value_byte_size_covers_every_variant() {
    let own = std::mem::size_of::<TypedValue>();
    for value in [
        TypedValue::Int(1),
        TypedValue::Bool(true),
        TypedValue::Unit,
        TypedValue::Pid(3),
    ] {
        assert_eq!(value.byte_size(), own);
    }
    assert_eq!(TypedValue::IntList(vec![1, 2, 3]).byte_size(), own + 24);
    assert_eq!(
        TypedValue::Buffer(TypedBuffer::Bytes(vec![1, 2])).byte_size(),
        own + 2
    );
    assert_eq!(
        TypedValue::List(vec![TypedValue::Int(1), TypedValue::Int(2)]).byte_size(),
        own + own * 2
    );
    assert_eq!(
        TypedValue::Record(vec![TypedValue::Bool(false)]).byte_size(),
        own + own
    );
}

#[test]
fn validate_against_accepts_and_rejects_scalar_values() {
    assert!(check(&TypedValue::Int(5), ValueType::Int, &[]).is_ok());
    assert!(check(&TypedValue::Int(-3), ValueType::Float, &[]).is_ok());
    assert!(check(&TypedValue::Bool(true), ValueType::Bool, &[]).is_ok());
    assert!(check(&TypedValue::Int(1), ValueType::Bool, &[]).is_ok());
    assert!(check(&TypedValue::Int(0), ValueType::Bool, &[]).is_ok());
    assert!(check(&TypedValue::Int(2), ValueType::Bool, &[]).is_err());
    assert!(check(&TypedValue::Unit, ValueType::Unit, &[]).is_ok());
    assert!(check(&TypedValue::Int(0), ValueType::Unit, &[]).is_ok());
    assert!(check(&TypedValue::Int(1), ValueType::Unit, &[]).is_err());
    assert!(check(&TypedValue::Pid(7), ValueType::Pid, &[]).is_ok());
    assert!(check(&TypedValue::Int(7), ValueType::Pid, &[]).is_ok());
    assert!(check(&TypedValue::Pid(-1), ValueType::Pid, &[]).is_err());
    assert!(check(&TypedValue::Int(-1), ValueType::Pid, &[]).is_err());
    assert!(check(&TypedValue::Bool(true), ValueType::Int, &[]).is_err());
    assert!(check(&TypedValue::Unit, ValueType::Int, &[]).is_err());
}

#[test]
fn message_payloads_reject_request_ids_nested_in_collections() {
    let map_schemas = [MapSchema {
        key: ValueType::Int,
        value: ValueType::RequestId,
    }];
    let mut nodes = 0;
    let mut total = 0;
    assert_eq!(
        TypedValue::Map(vec![(TypedValue::Int(1), TypedValue::Int(7))]).validate_against(
            ValueType::MapRef(0),
            SchemaSet::new(&[], &[], &map_schemas),
            0,
            &mut nodes,
            &mut total,
        ),
        Err("typed list value type mismatch")
    );
    assert_eq!(
        check(
            &TypedValue::IntList(vec![1]),
            ValueType::TypedListRef(0),
            &[ValueType::RequestId]
        ),
        Err("typed list scalar element mismatch")
    );
}

#[test]
fn validate_against_checks_buffer_kinds_and_byte_budget() {
    let bytes = TypedBuffer::Bytes(vec![1, 2, 3]);
    let text = TypedBuffer::String("hey".into());
    let shared_bytes = TypedBuffer::Shared(Arc::from(&b"ab"[..]), None);
    let shared_text = TypedBuffer::Shared(Arc::from(&b"ab"[..]), Some(2));
    assert!(check(&TypedValue::Buffer(bytes.clone()), ValueType::BytesRef, &[]).is_ok());
    assert!(check(&TypedValue::Buffer(text.clone()), ValueType::StringRef, &[]).is_ok());
    assert!(check(&TypedValue::Buffer(text.clone()), ValueType::JsonRef, &[]).is_ok());
    assert!(check(&TypedValue::Buffer(shared_bytes), ValueType::BytesRef, &[]).is_ok());
    assert!(
        check(
            &TypedValue::Buffer(shared_text.clone()),
            ValueType::StringRef,
            &[]
        )
        .is_ok()
    );
    assert!(check(&TypedValue::Buffer(text.clone()), ValueType::BytesRef, &[]).is_err());
    assert!(check(&TypedValue::Buffer(bytes), ValueType::StringRef, &[]).is_err());
    assert!(check(&TypedValue::Buffer(shared_text), ValueType::BytesRef, &[]).is_err());

    let mut nodes = 0;
    let mut total = 0;
    TypedValue::Buffer(TypedBuffer::Bytes(vec![0; 4]))
        .validate_against(
            ValueType::BytesRef,
            SchemaSet::EMPTY,
            0,
            &mut nodes,
            &mut total,
        )
        .unwrap();
    assert_eq!(total, 4);

    let mut nodes = 0;
    let mut total = MAX_MESSAGE_BYTES - 1;
    assert_eq!(
        TypedValue::Buffer(TypedBuffer::Bytes(vec![0; 4])).validate_against(
            ValueType::BytesRef,
            SchemaSet::EMPTY,
            0,
            &mut nodes,
            &mut total
        ),
        Err("typed list byte limit exceeded")
    );
}

#[test]
fn validate_against_enforces_depth_and_node_limits() {
    let mut nodes = 0;
    let mut total = 0;
    assert_eq!(
        TypedValue::Int(1).validate_against(
            ValueType::Int,
            SchemaSet::EMPTY,
            MAX_LIST_DEPTH + 1,
            &mut nodes,
            &mut total
        ),
        Err("typed list nesting exceeds limit")
    );
    let mut nodes = MAX_TYPED_LIST_NODES;
    let mut total = 0;
    assert_eq!(
        TypedValue::Int(1).validate_against(
            ValueType::Int,
            SchemaSet::EMPTY,
            0,
            &mut nodes,
            &mut total,
        ),
        Err("typed list node limit exceeded")
    );
}

#[test]
fn validate_against_handles_list_and_typed_list_arms() {
    assert!(check(&TypedValue::IntList(vec![1, 2]), ValueType::ListRef, &[]).is_ok());
    assert!(
        check(
            &TypedValue::List(vec![TypedValue::Int(1), TypedValue::Int(2)]),
            ValueType::ListRef,
            &[]
        )
        .is_ok()
    );
    assert!(
        check(
            &TypedValue::List(vec![TypedValue::Bool(true)]),
            ValueType::ListRef,
            &[]
        )
        .is_err()
    );

    let int_schema = [ValueType::Int];
    assert!(
        check(
            &TypedValue::IntList(vec![1, 2]),
            ValueType::TypedListRef(0),
            &int_schema
        )
        .is_ok()
    );
    assert_eq!(
        check(
            &TypedValue::IntList(vec![1]),
            ValueType::TypedListRef(0),
            &[]
        ),
        Err("invalid typed list schema")
    );
    assert_eq!(
        check(
            &TypedValue::List(vec![TypedValue::Int(1)]),
            ValueType::TypedListRef(0),
            &[]
        ),
        Err("invalid typed list schema")
    );
    assert!(
        check(
            &TypedValue::IntList(vec![1]),
            ValueType::TypedListRef(0),
            &[ValueType::StringRef]
        )
        .is_err()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![]),
            ValueType::TypedListRef(0),
            &[ValueType::StringRef]
        )
        .is_ok()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![0, 1]),
            ValueType::TypedListRef(0),
            &[ValueType::Bool]
        )
        .is_ok()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![2]),
            ValueType::TypedListRef(0),
            &[ValueType::Bool]
        )
        .is_err()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![0]),
            ValueType::TypedListRef(0),
            &[ValueType::Unit]
        )
        .is_ok()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![1]),
            ValueType::TypedListRef(0),
            &[ValueType::Unit]
        )
        .is_err()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![3]),
            ValueType::TypedListRef(0),
            &[ValueType::Pid]
        )
        .is_ok()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![-1]),
            ValueType::TypedListRef(0),
            &[ValueType::Pid]
        )
        .is_err()
    );
    assert!(
        check(
            &TypedValue::IntList(vec![1]),
            ValueType::TypedListRef(0),
            &[ValueType::RequestId]
        )
        .is_err()
    );
    assert!(
        check(
            &TypedValue::List(vec![TypedValue::Int(1)]),
            ValueType::TypedListRef(0),
            &int_schema
        )
        .is_ok()
    );
    assert!(
        check(
            &TypedValue::List(vec![TypedValue::Bool(true)]),
            ValueType::TypedListRef(0),
            &int_schema
        )
        .is_err()
    );

    let mut nodes = MAX_TYPED_LIST_NODES - 1;
    let mut total = 0;
    assert_eq!(
        TypedValue::IntList(vec![1, 2]).validate_against(
            ValueType::ListRef,
            SchemaSet::EMPTY,
            0,
            &mut nodes,
            &mut total
        ),
        Err("typed list node limit exceeded")
    );
    let mut nodes = MAX_TYPED_LIST_NODES - 1;
    let mut total = 0;
    assert_eq!(
        TypedValue::IntList(vec![1, 2]).validate_against(
            ValueType::TypedListRef(0),
            SchemaSet::new(&[], &int_schema, &[]),
            0,
            &mut nodes,
            &mut total
        ),
        Err("typed list node limit exceeded")
    );
}

#[test]
fn validate_against_handles_record_arms() {
    let records = [RecordSchema {
        name: "Point".into(),
        fields: vec![("x".into(), ValueType::Int), ("y".into(), ValueType::Int)],
    }];
    let value = TypedValue::Record(vec![TypedValue::Int(1), TypedValue::Int(2)]);
    assert!(check_records(&value, ValueType::RecordRef(0), &records).is_ok());
    assert_eq!(
        check_records(
            &TypedValue::Record(vec![TypedValue::Int(1)]),
            ValueType::RecordRef(0),
            &records
        ),
        Err("record field count mismatch in typed list")
    );
    assert_eq!(
        check_records(&value, ValueType::RecordRef(1), &records),
        Err("invalid record schema in typed list")
    );
    let bad = TypedValue::Record(vec![TypedValue::Int(1), TypedValue::Bool(true)]);
    assert!(check_records(&bad, ValueType::RecordRef(0), &records).is_err());
}

#[test]
fn typed_list_payload_from_entries_charges_and_indexes() {
    let account = new_account(1 << 20);
    let payload = TypedListPayload::from_entries(
        &account,
        vec![(0, TypedValue::Int(7)), (2, TypedValue::Bool(true))],
    )
    .unwrap();
    assert!(!payload.is_empty());
    assert_eq!(payload.mask(), 0b101);
    assert_eq!(payload.get(0), Some(&TypedValue::Int(7)));
    assert_eq!(payload.get(1), None);
    assert_eq!(payload.get(2), Some(&TypedValue::Bool(true)));
    assert!(account.used().bytes > 0);
    drop(payload);
    assert_eq!(account.used(), Resources::default());

    let empty = TypedListPayload::from_entries(&account, Vec::new()).unwrap();
    assert!(empty.is_empty());
    assert_eq!(empty.mask(), 0);
    drop(empty);
    assert_eq!(account.used(), Resources::default());

    let tiny = new_account(1);
    assert!(TypedListPayload::from_entries(&tiny, vec![(0, TypedValue::Int(1))]).is_err());
}

#[test]
fn typed_list_payload_shift_and_mask_boundaries() {
    let account = new_account(1 << 20);
    let payload = TypedListPayload::from_entries(
        &account,
        vec![
            (0, TypedValue::Int(1)),
            (1, TypedValue::Int(2)),
            (63, TypedValue::Int(3)),
        ],
    )
    .unwrap();
    assert_eq!(payload.mask(), (1 << 0) | (1 << 1) | (1 << 63));
    let shifted = payload.shift(1);
    assert_eq!(shifted.mask(), (1 << 1) | (1 << 2));
    assert_eq!(shifted.get(0), None);
    assert_eq!(shifted.get(1), Some(&TypedValue::Int(1)));
    assert_eq!(shifted.get(2), Some(&TypedValue::Int(2)));
    assert_eq!(shifted.get(3), None);
    assert_eq!(shifted.get(300), None);
    assert!(shifted.get(65).is_none());
    assert_eq!(payload.shift(255).shift(2).mask(), 0);
    drop(shifted);
    drop(payload);
    assert_eq!(account.used(), Resources::default());
}

#[test]
fn typed_list_reply_requires_process_account_and_tracks_length() {
    let runtime = ResourceAccount::runtime(budget(1 << 20));
    let tenant = runtime.tenant(budget(1 << 20)).unwrap();
    let err = TypedListReply::new(&runtime, TypedValue::Int(1)).unwrap_err();
    assert!(err.contains("process account"));
    assert!(TypedListReply::new(&tenant, TypedValue::Int(1)).is_err());

    let account = tenant.process(budget(1 << 20)).unwrap();
    let list = TypedListReply::new(&account, TypedValue::IntList(vec![1, 2])).unwrap();
    assert_eq!(list.len(), 2);
    assert!(!list.is_empty());
    let nested = TypedListReply::new(
        &account,
        TypedValue::List(vec![TypedValue::Int(1), TypedValue::Int(2)]),
    )
    .unwrap();
    assert_eq!(nested.len(), 2);
    let empty = TypedListReply::new(&account, TypedValue::List(vec![])).unwrap();
    assert_eq!(empty.len(), 0);
    assert!(empty.is_empty());
    let scalar = TypedListReply::new(&account, TypedValue::Int(1)).unwrap();
    assert_eq!(scalar.len(), 0);
    assert!(scalar.is_empty());
    assert_eq!(list, list.clone());
    assert_ne!(list, scalar);
    assert!(format!("{list:?}").contains("TypedListReply"));

    let payload = list.clone().into_payload(2);
    assert_eq!(payload.get(2), Some(&TypedValue::IntList(vec![1, 2])));
    assert_eq!(payload.get(3), None);
    assert_eq!(payload.mask(), 1 << 2);
    assert!(!payload.is_empty());
    assert_eq!(list.clone().into_payload(63).mask(), 1 << 63);
    assert_eq!(list.clone().into_payload(64).mask(), 0);
    assert_eq!(list.clone().into_payload(255).mask(), 0);
    drop(payload);
    drop((list, nested, empty, scalar));
    assert_eq!(account.used(), Resources::default());

    let tiny = new_account(1);
    assert!(TypedListReply::new(&tiny, TypedValue::Int(1)).is_err());
}

#[test]
fn shared_int_list_validates_bounds_types_and_equality() {
    let encoded = crate::heap::encode_int_slice(&[10, 20, 30, 40]);
    let slice = SharedIntSlice {
        data: Arc::clone(&encoded),
        start: 1,
        len: 2,
    };
    let shared_val = TypedValue::SharedIntList(slice.clone());
    assert_eq!(shared_val, TypedValue::IntList(vec![20, 30]));
    assert_eq!(TypedValue::IntList(vec![20, 30]), shared_val);
    assert_ne!(shared_val, TypedValue::IntList(vec![20, 31]));
    assert_eq!(
        shared_val.byte_size(),
        std::mem::size_of::<TypedValue>() + encoded.len()
    );

    assert!(check(&shared_val, ValueType::ListRef, &[]).is_ok());
    assert!(check(&shared_val, ValueType::TypedListRef(0), &[ValueType::Int]).is_ok());
    assert!(check(&shared_val, ValueType::TypedListRef(0), &[ValueType::Pid]).is_ok());
    assert!(check(&shared_val, ValueType::TypedListRef(0), &[ValueType::Bool]).is_err());
    assert!(
        check(
            &shared_val,
            ValueType::TypedListRef(0),
            &[ValueType::StringRef]
        )
        .is_err()
    );
    assert!(
        check(
            &shared_val,
            ValueType::TypedListRef(0),
            &[ValueType::RequestId]
        )
        .is_err()
    );

    let empty = TypedValue::SharedIntList(SharedIntSlice {
        data: Arc::clone(&encoded),
        start: 4,
        len: 0,
    });
    assert!(check(&empty, ValueType::TypedListRef(0), &[ValueType::StringRef]).is_ok());

    let unaligned = TypedValue::SharedIntList(SharedIntSlice {
        data: Arc::from(&[1u8, 2, 3][..]),
        start: 0,
        len: 0,
    });
    assert_eq!(
        check(&unaligned, ValueType::ListRef, &[]),
        Err("typed shared int slice out of bounds")
    );
    let oob = TypedValue::SharedIntList(SharedIntSlice {
        data: Arc::clone(&encoded),
        start: 3,
        len: 2,
    });
    assert_eq!(
        check(&oob, ValueType::TypedListRef(0), &[ValueType::Int]),
        Err("typed shared int slice out of bounds")
    );

    let account = new_account(1 << 20);
    let reply = TypedListReply::new(&account, shared_val).unwrap();
    assert_eq!(reply.len(), 2);
    drop(reply);
    assert_eq!(account.used(), Resources::default());
}
