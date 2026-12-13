use crate::{MAX_RECORD_REPLY_NODES, ValueType, valid_name};
use serde::{Deserialize, Serialize};

pub const MAX_LIST_SCHEMAS: usize = 32;
pub const MAX_LIST_DEPTH: usize = 16;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordSchema {
    pub name: String,
    pub fields: Vec<(String, ValueType)>,
}

#[derive(Clone, Copy, Debug)]
pub struct RecordExpansion {
    pub fields: [ValueType; MAX_RECORD_REPLY_NODES],
    pub count: usize,
    pub nodes: usize,
}

pub fn expand_record_schema(
    records: &[RecordSchema],
    root: u16,
) -> Result<RecordExpansion, String> {
    fn visit(
        records: &[RecordSchema],
        schema: u16,
        expansion: &mut RecordExpansion,
    ) -> Result<(), String> {
        expansion.nodes += 1;
        if expansion.nodes > MAX_RECORD_REPLY_NODES {
            return Err("record reply expansion exceeds 64 total nodes".into());
        }
        let record = records
            .get(usize::from(schema))
            .ok_or("record reply references an unknown schema")?;
        for (_, ty) in &record.fields {
            if let ValueType::RecordRef(nested) = ty {
                visit(records, *nested, expansion)?;
            } else {
                expansion.nodes += 1;
                if expansion.nodes > MAX_RECORD_REPLY_NODES
                    || expansion.count == MAX_RECORD_REPLY_NODES
                {
                    return Err("record reply expansion exceeds 64 total nodes".into());
                }
                if *ty == ValueType::RequestId {
                    return Err("record reply cannot contain RequestId capabilities".into());
                }
                if *ty == ValueType::MapRef {
                    return Err("record reply cannot contain map values".into());
                }
                expansion.fields[expansion.count] = *ty;
                expansion.count += 1;
            }
        }
        Ok(())
    }

    let mut expansion = RecordExpansion {
        fields: [ValueType::Unit; MAX_RECORD_REPLY_NODES],
        count: 0,
        nodes: 0,
    };
    visit(records, root, &mut expansion)?;
    Ok(expansion)
}

pub fn equivalent_types(
    left_records: &[RecordSchema],
    left: ValueType,
    right_records: &[RecordSchema],
    right: ValueType,
) -> bool {
    equivalent_types_with_lists(left_records, &[], left, right_records, &[], right)
}

pub fn equivalent_types_with_lists(
    left_records: &[RecordSchema],
    left_lists: &[ValueType],
    left: ValueType,
    right_records: &[RecordSchema],
    right_lists: &[ValueType],
    right: ValueType,
) -> bool {
    fn equal(
        left_records: &[RecordSchema],
        left_lists: &[ValueType],
        left: ValueType,
        right_records: &[RecordSchema],
        right_lists: &[ValueType],
        right: ValueType,
        remaining: &mut usize,
    ) -> bool {
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        match (left, right) {
            (ValueType::RecordRef(left), ValueType::RecordRef(right)) => {
                let (Some(left), Some(right)) = (
                    left_records.get(usize::from(left)),
                    right_records.get(usize::from(right)),
                ) else {
                    return false;
                };
                left.name == right.name
                    && left.fields.len() == right.fields.len()
                    && left.fields.iter().zip(&right.fields).all(
                        |((left_name, left_type), (right_name, right_type))| {
                            left_name == right_name
                                && equal(
                                    left_records,
                                    left_lists,
                                    *left_type,
                                    right_records,
                                    right_lists,
                                    *right_type,
                                    remaining,
                                )
                        },
                    )
            }
            (ValueType::TypedListRef(l), ValueType::TypedListRef(r)) => {
                let (Some(&l_elem), Some(&r_elem)) = (
                    left_lists.get(usize::from(l)),
                    right_lists.get(usize::from(r)),
                ) else {
                    return false;
                };
                equal(
                    left_records,
                    left_lists,
                    l_elem,
                    right_records,
                    right_lists,
                    r_elem,
                    remaining,
                )
            }
            (ValueType::ListRef, ValueType::TypedListRef(r)) => {
                right_lists.get(usize::from(r)) == Some(&ValueType::Int)
            }
            (ValueType::TypedListRef(l), ValueType::ListRef) => {
                left_lists.get(usize::from(l)) == Some(&ValueType::Int)
            }
            (left, right) => left == right,
        }
    }

    let mut remaining = MAX_RECORD_REPLY_NODES;
    equal(
        left_records,
        left_lists,
        left,
        right_records,
        right_lists,
        right,
        &mut remaining,
    )
}

pub fn validate_records(records: &[RecordSchema]) -> Result<(), String> {
    validate_records_and_lists(records, &[])
}

pub fn validate_records_and_lists(
    records: &[RecordSchema],
    list_schemas: &[ValueType],
) -> Result<(), String> {
    if records.len() > 32 {
        return Err("record schema count exceeds 32".into());
    }
    if list_schemas.len() > MAX_LIST_SCHEMAS {
        return Err("list schema count exceeds 32".into());
    }
    let mut names = std::collections::HashSet::new();
    for (index, record) in records.iter().enumerate() {
        if !valid_name(&record.name) || !names.insert(&record.name) || record.fields.len() > 8 {
            return Err("invalid or duplicate record schema name or field count".into());
        }
        let allow_request_id = record.name == "$State";
        let mut fields = std::collections::HashSet::new();
        for (name, ty) in &record.fields {
            if !valid_name(name)
                || !fields.insert(name)
                || (*ty == ValueType::RequestId && !allow_request_id)
                || matches!(ty, ValueType::RecordRef(target) if usize::from(*target) >= index)
                || matches!(ty, ValueType::TypedListRef(target) if usize::from(*target) >= list_schemas.len())
            {
                return Err("invalid record field name, type or forward reference".into());
            }
        }
    }
    for (index, &elem) in list_schemas.iter().enumerate() {
        if elem == ValueType::RequestId
            || matches!(elem, ValueType::RecordRef(target) if usize::from(target) >= records.len())
            || matches!(elem, ValueType::TypedListRef(target) if usize::from(target) >= index)
        {
            return Err("invalid list schema element type or forward reference".into());
        }
    }
    fn check_depth(
        ty: ValueType,
        records: &[RecordSchema],
        list_schemas: &[ValueType],
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_LIST_DEPTH * 2 {
            return Err("recursive record/list schema cycle or depth exceeded".into());
        }
        match ty {
            ValueType::RecordRef(idx) => {
                for (_, field_ty) in &records[usize::from(idx)].fields {
                    check_depth(*field_ty, records, list_schemas, depth + 1)?;
                }
            }
            ValueType::TypedListRef(idx) => {
                check_depth(
                    list_schemas[usize::from(idx)],
                    records,
                    list_schemas,
                    depth + 1,
                )?;
            }
            _ => {}
        }
        Ok(())
    }
    for (index, _) in list_schemas.iter().enumerate() {
        check_depth(
            ValueType::TypedListRef(index as u16),
            records,
            list_schemas,
            0,
        )?;
    }
    Ok(())
}

pub fn type_contains_map(
    ty: ValueType,
    records: &[RecordSchema],
    list_schemas: &[ValueType],
) -> bool {
    fn visit(
        ty: ValueType,
        records: &[RecordSchema],
        list_schemas: &[ValueType],
        depth: usize,
    ) -> bool {
        if depth > MAX_LIST_DEPTH * 2 {
            return true;
        }
        match ty {
            ValueType::MapRef => true,
            ValueType::RecordRef(idx) => records.get(usize::from(idx)).is_some_and(|r| {
                r.fields
                    .iter()
                    .any(|(_, f)| visit(*f, records, list_schemas, depth + 1))
            }),
            ValueType::TypedListRef(idx) => list_schemas
                .get(usize::from(idx))
                .is_some_and(|elem| visit(*elem, records, list_schemas, depth + 1)),
            _ => false,
        }
    }
    visit(ty, records, list_schemas, 0)
}
