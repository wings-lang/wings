use crate::{MAX_RECORD_FIELDS, MAX_RECORD_REPLY_NODES, ValueType, valid_name};
use serde::{Deserialize, Serialize};

pub const MAX_LIST_SCHEMAS: usize = 32;
pub const MAX_MAP_SCHEMAS: usize = 32;
pub const MAX_LIST_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapSchema {
    pub key: ValueType,
    pub value: ValueType,
}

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

#[derive(Clone, Copy)]
pub struct SchemaSet<'a> {
    pub records: &'a [RecordSchema],
    pub lists: &'a [ValueType],
    pub maps: &'a [MapSchema],
}

impl<'a> SchemaSet<'a> {
    pub const fn new(
        records: &'a [RecordSchema],
        lists: &'a [ValueType],
        maps: &'a [MapSchema],
    ) -> Self {
        Self {
            records,
            lists,
            maps,
        }
    }
}

pub fn equivalent_types_with_lists(
    left_records: &[RecordSchema],
    left_lists: &[ValueType],
    left: ValueType,
    right_records: &[RecordSchema],
    right_lists: &[ValueType],
    right: ValueType,
) -> bool {
    equivalent_types_with_schemas(
        SchemaSet::new(left_records, left_lists, &[]),
        left,
        SchemaSet::new(right_records, right_lists, &[]),
        right,
    )
}

pub fn equivalent_types_with_schemas(
    left: SchemaSet<'_>,
    left_ty: ValueType,
    right: SchemaSet<'_>,
    right_ty: ValueType,
) -> bool {
    fn equal(
        left: SchemaSet<'_>,
        left_ty: ValueType,
        right: SchemaSet<'_>,
        right_ty: ValueType,
        remaining: &mut usize,
    ) -> bool {
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        match (left_ty, right_ty) {
            (ValueType::RecordRef(l_idx), ValueType::RecordRef(r_idx)) => {
                let (Some(l_rec), Some(r_rec)) = (
                    left.records.get(usize::from(l_idx)),
                    right.records.get(usize::from(r_idx)),
                ) else {
                    return false;
                };
                l_rec.name == r_rec.name
                    && l_rec.fields.len() == r_rec.fields.len()
                    && l_rec.fields.iter().zip(&r_rec.fields).all(
                        |((left_name, left_type), (right_name, right_type))| {
                            left_name == right_name
                                && equal(left, *left_type, right, *right_type, remaining)
                        },
                    )
            }
            (ValueType::TypedListRef(l), ValueType::TypedListRef(r)) => {
                let (Some(&l_elem), Some(&r_elem)) = (
                    left.lists.get(usize::from(l)),
                    right.lists.get(usize::from(r)),
                ) else {
                    return false;
                };
                equal(left, l_elem, right, r_elem, remaining)
            }
            (ValueType::MapRef(l), ValueType::MapRef(r)) => {
                let (Some(&l_map), Some(&r_map)) = (
                    left.maps.get(usize::from(l)),
                    right.maps.get(usize::from(r)),
                ) else {
                    return false;
                };
                equal(left, l_map.key, right, r_map.key, remaining)
                    && equal(left, l_map.value, right, r_map.value, remaining)
            }
            (ValueType::ListRef, ValueType::TypedListRef(r)) => {
                right.lists.get(usize::from(r)) == Some(&ValueType::Int)
            }
            (ValueType::TypedListRef(l), ValueType::ListRef) => {
                left.lists.get(usize::from(l)) == Some(&ValueType::Int)
            }
            (l, r) => l == r,
        }
    }

    let mut remaining = MAX_RECORD_REPLY_NODES;
    equal(left, left_ty, right, right_ty, &mut remaining)
}

/// Returns whether a schema type transitively contains a `RequestId`
/// capability. Callers use this to keep local `req` collections out of
/// cross-actor message signatures and replies.
pub fn contains_request_id(
    ty: ValueType,
    records: &[RecordSchema],
    list_schemas: &[ValueType],
    map_schemas: &[MapSchema],
) -> bool {
    fn visit(
        ty: ValueType,
        records: &[RecordSchema],
        list_schemas: &[ValueType],
        map_schemas: &[MapSchema],
        depth: usize,
    ) -> bool {
        if depth > MAX_LIST_DEPTH * 2 {
            return true;
        }
        match ty {
            ValueType::RequestId => true,
            ValueType::TypedListRef(index) => list_schemas
                .get(usize::from(index))
                .is_some_and(|elem| visit(*elem, records, list_schemas, map_schemas, depth + 1)),
            ValueType::MapRef(index) => map_schemas.get(usize::from(index)).is_some_and(|map| {
                visit(map.key, records, list_schemas, map_schemas, depth + 1)
                    || visit(map.value, records, list_schemas, map_schemas, depth + 1)
            }),
            ValueType::RecordRef(index) => records.get(usize::from(index)).is_some_and(|record| {
                record
                    .fields
                    .iter()
                    .any(|(_, field)| visit(*field, records, list_schemas, map_schemas, depth + 1))
            }),
            _ => false,
        }
    }
    visit(ty, records, list_schemas, map_schemas, 0)
}

pub fn validate_records(records: &[RecordSchema]) -> Result<(), String> {
    validate_records_and_lists(records, &[])
}

pub fn validate_records_and_lists(
    records: &[RecordSchema],
    list_schemas: &[ValueType],
) -> Result<(), String> {
    validate_schemas(records, list_schemas, &[])
}

pub fn validate_schemas(
    records: &[RecordSchema],
    list_schemas: &[ValueType],
    map_schemas: &[MapSchema],
) -> Result<(), String> {
    if records.len() > crate::MAX_RECORD_SCHEMAS {
        return Err(format!(
            "record schema count exceeds {}",
            crate::MAX_RECORD_SCHEMAS
        ));
    }
    if list_schemas.len() > MAX_LIST_SCHEMAS {
        return Err("list schema count exceeds 32".into());
    }
    if map_schemas.len() > MAX_MAP_SCHEMAS {
        return Err("map schema count exceeds 32".into());
    }
    let mut names = std::collections::HashSet::new();
    for (index, record) in records.iter().enumerate() {
        if !valid_name(&record.name)
            || !names.insert(&record.name)
            || record.fields.len() > MAX_RECORD_FIELDS
        {
            return Err("invalid or duplicate record schema name or field count".into());
        }
        let allow_request_id = record.name == "$State" || record.name.starts_with("$Submit$");
        let mut fields = std::collections::HashSet::new();
        for (name, ty) in &record.fields {
            if !valid_name(name)
                || !fields.insert(name)
                || (*ty == ValueType::RequestId && !allow_request_id)
                || matches!(ty, ValueType::RecordRef(target) if usize::from(*target) >= index)
                || matches!(ty, ValueType::TypedListRef(target) if usize::from(*target) >= list_schemas.len())
                || matches!(ty, ValueType::MapRef(target) if usize::from(*target) >= map_schemas.len())
            {
                return Err("invalid record field name, type or forward reference".into());
            }
        }
    }
    for (index, &elem) in list_schemas.iter().enumerate() {
        if matches!(elem, ValueType::RecordRef(target) if usize::from(target) >= records.len())
            || matches!(elem, ValueType::TypedListRef(target) if usize::from(target) >= index)
            || matches!(elem, ValueType::MapRef(target) if usize::from(target) >= map_schemas.len())
        {
            return Err("invalid list schema element type or forward reference".into());
        }
    }
    for (index, &map) in map_schemas.iter().enumerate() {
        if !matches!(
            map.key,
            ValueType::Int | ValueType::StringRef | ValueType::Pid
        ) || map.value == ValueType::Unit
            || matches!(map.value, ValueType::RecordRef(target) if usize::from(target) >= records.len())
            || matches!(map.value, ValueType::TypedListRef(target) if usize::from(target) >= list_schemas.len())
            || matches!(map.value, ValueType::MapRef(target) if usize::from(target) >= index)
        {
            return Err("invalid map schema key/value type or forward reference".into());
        }
    }
    fn check_depth(
        ty: ValueType,
        records: &[RecordSchema],
        list_schemas: &[ValueType],
        map_schemas: &[MapSchema],
        depth: usize,
    ) -> Result<(), String> {
        if depth > MAX_LIST_DEPTH * 2 {
            return Err("recursive record/list/map schema cycle or depth exceeded".into());
        }
        match ty {
            ValueType::RecordRef(idx) => {
                for (_, field_ty) in &records[usize::from(idx)].fields {
                    check_depth(*field_ty, records, list_schemas, map_schemas, depth + 1)?;
                }
            }
            ValueType::TypedListRef(idx) => {
                check_depth(
                    list_schemas[usize::from(idx)],
                    records,
                    list_schemas,
                    map_schemas,
                    depth + 1,
                )?;
            }
            ValueType::MapRef(idx) => {
                check_depth(
                    map_schemas[usize::from(idx)].value,
                    records,
                    list_schemas,
                    map_schemas,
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
            map_schemas,
            0,
        )?;
    }
    for (index, _) in map_schemas.iter().enumerate() {
        check_depth(
            ValueType::MapRef(index as u16),
            records,
            list_schemas,
            map_schemas,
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
            ValueType::MapRef(_) => true,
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
