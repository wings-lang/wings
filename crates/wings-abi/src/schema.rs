use crate::{MAX_RECORD_FIELDS, MAX_RECORD_REPLY_NODES, ValueType, valid_name};
use serde::{Deserialize, Serialize};

/// Maximum distinct list element schemas in an actor's [`TypeSchemas::lists`].
/// Every list type used by the actor — including `[int]` — occupies one entry
/// on demand and counts toward this bound.
pub const MAX_LIST_SCHEMAS: usize = 32;
pub const MAX_MAP_SCHEMAS: usize = 32;
pub const MAX_LIST_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MapSchema {
    pub key: ValueType,
    pub value: ValueType,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordSchema {
    pub name: String,
    pub fields: Vec<(String, ValueType)>,
}

/// Owned type schema tables for a single actor: named records, typed lists,
/// and maps. Borrow through [`TypeSchemas::as_ref`] as a zero-copy
/// [`SchemaSet`] for validation, heap layout construction, and cross-actor
/// message matching.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TypeSchemas {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<RecordSchema>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lists: Vec<ValueType>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub maps: Vec<MapSchema>,
}

impl TypeSchemas {
    pub fn as_ref(&self) -> SchemaSet<'_> {
        SchemaSet::new(&self.records, &self.lists, &self.maps)
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty() && self.lists.is_empty() && self.maps.is_empty()
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SchemaSet<'a> {
    pub records: &'a [RecordSchema],
    pub lists: &'a [ValueType],
    pub maps: &'a [MapSchema],
}

impl<'a> SchemaSet<'a> {
    pub const EMPTY: Self = Self::new(&[], &[], &[]);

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

    pub const fn records_only(records: &'a [RecordSchema]) -> Self {
        Self::new(records, &[], &[])
    }

    /// Resolves the element type of a `ValueType::ListRef(index)` without allocation.
    #[inline]
    pub fn list_element(self, index: u16) -> Option<ValueType> {
        self.lists.get(usize::from(index)).copied()
    }

    /// Returns whether `ty` is a `[int]` list under this schema table.
    #[inline]
    pub fn is_int_list(self, ty: ValueType) -> bool {
        matches!(ty, ValueType::ListRef(idx) if self.list_element(idx) == Some(ValueType::Int))
    }

    /// Returns whether `ty` is a non-reference scalar list (`[int]`, `[float]`, `[bool]`, etc.).
    #[inline]
    pub fn is_scalar_list(self, ty: ValueType) -> bool {
        matches!(
            ty,
            ValueType::ListRef(idx)
                if self.list_element(idx).is_some_and(|elem| !elem.is_reference())
        )
    }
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
            (ValueType::ListRef(l), ValueType::ListRef(r)) => {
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
            (l, r) => l == r,
        }
    }

    let mut remaining = MAX_RECORD_REPLY_NODES;
    equal(left, left_ty, right, right_ty, &mut remaining)
}

/// Returns whether a schema type transitively contains a `RequestId`
/// capability. Callers use this to keep local `req` collections out of
/// cross-actor message signatures and replies.
pub fn contains_request_id(ty: ValueType, schemas: SchemaSet<'_>) -> bool {
    fn visit(ty: ValueType, schemas: SchemaSet<'_>, depth: usize) -> bool {
        if depth > MAX_LIST_DEPTH * 2 {
            return true;
        }
        match ty {
            ValueType::RequestId => true,
            ValueType::ListRef(index) => schemas
                .lists
                .get(usize::from(index))
                .is_some_and(|elem| visit(*elem, schemas, depth + 1)),
            ValueType::MapRef(index) => schemas.maps.get(usize::from(index)).is_some_and(|map| {
                visit(map.key, schemas, depth + 1) || visit(map.value, schemas, depth + 1)
            }),
            ValueType::RecordRef(index) => {
                schemas
                    .records
                    .get(usize::from(index))
                    .is_some_and(|record| {
                        record
                            .fields
                            .iter()
                            .any(|(_, field)| visit(*field, schemas, depth + 1))
                    })
            }
            _ => false,
        }
    }
    visit(ty, schemas, 0)
}

pub fn validate_schemas(schemas: SchemaSet<'_>) -> Result<(), String> {
    if schemas.records.len() > crate::MAX_RECORD_SCHEMAS {
        return Err(format!(
            "record schema count exceeds {}",
            crate::MAX_RECORD_SCHEMAS
        ));
    }
    if schemas.lists.len() > MAX_LIST_SCHEMAS {
        return Err("list schema count exceeds 32".into());
    }
    if schemas.maps.len() > MAX_MAP_SCHEMAS {
        return Err("map schema count exceeds 32".into());
    }
    let mut names = std::collections::HashSet::new();
    for (index, record) in schemas.records.iter().enumerate() {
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
                || matches!(ty, ValueType::ListRef(target) if usize::from(*target) >= schemas.lists.len())
                || matches!(ty, ValueType::MapRef(target) if usize::from(*target) >= schemas.maps.len())
            {
                return Err("invalid record field name, type or forward reference".into());
            }
        }
    }
    for (index, &elem) in schemas.lists.iter().enumerate() {
        if matches!(elem, ValueType::RecordRef(target) if usize::from(target) >= schemas.records.len())
            || matches!(elem, ValueType::ListRef(target) if usize::from(target) >= index)
            || matches!(elem, ValueType::MapRef(target) if usize::from(target) >= schemas.maps.len())
        {
            return Err("invalid list schema element type or forward reference".into());
        }
    }
    for (index, &map) in schemas.maps.iter().enumerate() {
        if !matches!(
            map.key,
            ValueType::Int | ValueType::StringRef | ValueType::Pid
        ) || map.value == ValueType::Unit
            || matches!(map.value, ValueType::RecordRef(target) if usize::from(target) >= schemas.records.len())
            || matches!(map.value, ValueType::ListRef(target) if usize::from(target) >= schemas.lists.len())
            || matches!(map.value, ValueType::MapRef(target) if usize::from(target) >= index)
        {
            return Err("invalid map schema key/value type or forward reference".into());
        }
    }
    fn check_depth(ty: ValueType, schemas: SchemaSet<'_>, depth: usize) -> Result<(), String> {
        if depth > MAX_LIST_DEPTH * 2 {
            return Err("recursive record/list/map schema cycle or depth exceeded".into());
        }
        match ty {
            ValueType::RecordRef(idx) => {
                for (_, field_ty) in &schemas.records[usize::from(idx)].fields {
                    check_depth(*field_ty, schemas, depth + 1)?;
                }
            }
            ValueType::ListRef(idx) => {
                check_depth(schemas.lists[usize::from(idx)], schemas, depth + 1)?;
            }
            ValueType::MapRef(idx) => {
                check_depth(schemas.maps[usize::from(idx)].value, schemas, depth + 1)?;
            }
            _ => {}
        }
        Ok(())
    }
    for (index, _) in schemas.lists.iter().enumerate() {
        check_depth(ValueType::ListRef(index as u16), schemas, 0)?;
    }
    for (index, _) in schemas.maps.iter().enumerate() {
        check_depth(ValueType::MapRef(index as u16), schemas, 0)?;
    }
    Ok(())
}

pub fn type_contains_map(ty: ValueType, schemas: SchemaSet<'_>) -> bool {
    fn visit(ty: ValueType, schemas: SchemaSet<'_>, depth: usize) -> bool {
        if depth > MAX_LIST_DEPTH * 2 {
            return true;
        }
        match ty {
            ValueType::MapRef(_) => true,
            ValueType::RecordRef(idx) => schemas
                .records
                .get(usize::from(idx))
                .is_some_and(|r| r.fields.iter().any(|(_, f)| visit(*f, schemas, depth + 1))),
            ValueType::ListRef(idx) => schemas
                .lists
                .get(usize::from(idx))
                .is_some_and(|elem| visit(*elem, schemas, depth + 1)),
            _ => false,
        }
    }
    visit(ty, schemas, 0)
}

/// Validates a `HandlerKind::Reply` handler's explicit `completion` type,
/// flattened ABI parameter prefix `(req, int, value_or_fields..., ...context)`,
/// record expansion, and context tail. Shared between IR and artifact validation.
pub fn validate_reply_handler_signature(
    completion: Option<ValueType>,
    reply: Option<ValueType>,
    has_source_parameters: bool,
    parameters: &[(String, ValueType)],
    context: &[ValueType],
    schemas: SchemaSet<'_>,
) -> Result<(), String> {
    if reply.is_some() || has_source_parameters {
        return Err("invalid Reply handler metadata".into());
    }
    if context
        .iter()
        .any(|ty| !crate::is_supported_context_type(*ty))
    {
        return Err("unsupported Reply handler context type".into());
    }
    let Some(ty) = completion else {
        return Err("Reply handler requires explicit completion metadata".into());
    };
    if !ty.is_supported_reply() || contains_request_id(ty, schemas) {
        return Err("invalid Reply handler completion type".into());
    }
    let bad_index = match ty {
        ValueType::RecordRef(idx) => usize::from(idx) >= schemas.records.len(),
        ValueType::ListRef(idx) => usize::from(idx) >= schemas.lists.len(),
        ValueType::MapRef(idx) => usize::from(idx) >= schemas.maps.len(),
        _ => false,
    };
    if bad_index {
        return Err("Reply handler completion references an unknown schema".into());
    }
    let ctx_len = context.len();
    if parameters.len() < 2 + ctx_len
        || parameters[0].1 != ValueType::RequestId
        || parameters[1].1 != ValueType::Int
    {
        return Err("invalid Reply handler signature".into());
    }
    if let ValueType::RecordRef(schema) = ty {
        let expansion = expand_record_schema(schemas.records, schema)?;
        if parameters.len() != 2 + expansion.count + ctx_len
            || parameters[2..2 + expansion.count]
                .iter()
                .zip(&expansion.fields[..expansion.count])
                .any(|((_, actual), expected)| actual != expected)
            || parameters[2 + expansion.count..]
                .iter()
                .zip(context)
                .any(|((_, actual), expected)| actual != expected)
        {
            return Err("named record completion fields do not match its schema".into());
        }
    } else if parameters.len() != 3 + ctx_len
        || parameters[2].1 != ty
        || parameters[3..]
            .iter()
            .zip(context)
            .any(|((_, actual), expected)| actual != expected)
    {
        return Err("invalid Reply handler signature".into());
    }
    Ok(())
}

/// Layer-neutral view of a handler's signature metadata shared between
/// `wings-ir` and `wings-artifact` validation.
#[derive(Clone, Copy, Debug)]
pub struct HandlerMetadataView<'a> {
    pub kind: crate::HandlerKind,
    pub reply: Option<ValueType>,
    pub completion: Option<ValueType>,
    pub has_source_parameters: bool,
    pub parameters: &'a [(String, ValueType)],
    pub context: &'a [ValueType],
    pub has_supervisor: bool,
}

/// Validates handler-kind invariants (`Message`, `Request`, `Down`, `Reply`,
/// `Supervisor`) shared by `wings-ir` and `wings-artifact`, while leaving
/// layer-specific checks (visibility, IR instructions, target compatibility)
/// to each caller.
pub fn validate_handler_metadata(
    handler: HandlerMetadataView<'_>,
    schemas: SchemaSet<'_>,
) -> Result<(), String> {
    match handler.kind {
        crate::HandlerKind::Message => {
            if handler.reply.is_some()
                || handler.completion.is_some()
                || !handler.context.is_empty()
            {
                return Err("invalid Message handler metadata".into());
            }
        }
        crate::HandlerKind::Request => {
            if handler.reply.is_none()
                || handler.completion.is_some()
                || !handler.context.is_empty()
            {
                return Err("invalid Request handler metadata".into());
            }
        }
        crate::HandlerKind::Down => {
            if handler.reply.is_some()
                || handler.completion.is_some()
                || !handler.context.is_empty()
                || handler.has_source_parameters
                || handler.parameters.len() != 2
                || handler.parameters[0].1 != ValueType::Pid
                || handler.parameters[1].1 != ValueType::Int
            {
                return Err("invalid Down handler signature".into());
            }
        }
        crate::HandlerKind::Reply => {
            validate_reply_handler_signature(
                handler.completion,
                handler.reply,
                handler.has_source_parameters,
                handler.parameters,
                handler.context,
                schemas,
            )?;
        }
        crate::HandlerKind::Supervisor => {
            if !handler.has_supervisor
                || handler.reply.is_some()
                || handler.completion.is_some()
                || !handler.context.is_empty()
                || handler.has_source_parameters
            {
                return Err("invalid Supervisor handler metadata".into());
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(name: &str, fields: Vec<(&str, ValueType)>) -> RecordSchema {
        RecordSchema {
            name: name.into(),
            fields: fields.into_iter().map(|(k, v)| (k.into(), v)).collect(),
        }
    }

    #[test]
    fn type_schemas_as_ref_borrows_without_copying() {
        let schemas = TypeSchemas {
            records: vec![record("Point", vec![("x", ValueType::Int)])],
            lists: vec![ValueType::RecordRef(0)],
            maps: vec![MapSchema {
                key: ValueType::StringRef,
                value: ValueType::ListRef(0),
            }],
        };
        let view = schemas.as_ref();
        assert_eq!(view.records.as_ptr(), schemas.records.as_ptr());
        assert_eq!(view.lists.as_ptr(), schemas.lists.as_ptr());
        assert_eq!(view.maps.as_ptr(), schemas.maps.as_ptr());
        assert!(validate_schemas(view).is_ok());
    }

    #[test]
    fn list_schema_capacity_counts_int_lists_and_nested_lists() {
        let mut schemas = TypeSchemas::default();
        schemas.lists.push(ValueType::Int);
        schemas.lists.push(ValueType::ListRef(0));
        for i in 0..(MAX_LIST_SCHEMAS - 2) {
            schemas
                .records
                .push(record(&format!("R{i}"), vec![("v", ValueType::Int)]));
            schemas.lists.push(ValueType::RecordRef(i as u16));
        }
        assert_eq!(schemas.lists.len(), MAX_LIST_SCHEMAS);
        assert!(schemas.as_ref().is_int_list(ValueType::ListRef(0)));
        assert!(!schemas.as_ref().is_int_list(ValueType::ListRef(1)));
        assert_eq!(
            schemas.as_ref().list_element(1),
            Some(ValueType::ListRef(0))
        );
        assert!(validate_schemas(schemas.as_ref()).is_ok());
        schemas.lists.push(ValueType::Bool);
        assert!(
            validate_schemas(schemas.as_ref())
                .unwrap_err()
                .contains("32")
        );
    }

    #[test]
    fn equivalent_types_matches_cross_actor_structures_at_different_indices() {
        let actor_a = TypeSchemas {
            records: vec![
                record(
                    "Item",
                    vec![("id", ValueType::Int), ("tag", ValueType::StringRef)],
                ),
                record("Batch", vec![("items", ValueType::ListRef(0))]),
            ],
            lists: vec![ValueType::RecordRef(0), ValueType::Int],
            maps: vec![MapSchema {
                key: ValueType::StringRef,
                value: ValueType::RecordRef(1),
            }],
        };
        let actor_b = TypeSchemas {
            records: vec![
                record("Unrelated", vec![("flag", ValueType::Bool)]),
                record(
                    "Item",
                    vec![("id", ValueType::Int), ("tag", ValueType::StringRef)],
                ),
                record("Other", vec![("n", ValueType::Int)]),
                record("Batch", vec![("items", ValueType::ListRef(1))]),
            ],
            lists: vec![ValueType::Int, ValueType::RecordRef(1)],
            maps: vec![
                MapSchema {
                    key: ValueType::Int,
                    value: ValueType::Bool,
                },
                MapSchema {
                    key: ValueType::StringRef,
                    value: ValueType::RecordRef(3),
                },
            ],
        };
        assert!(validate_schemas(actor_a.as_ref()).is_ok());
        assert!(validate_schemas(actor_b.as_ref()).is_ok());
        assert!(equivalent_types(
            actor_a.as_ref(),
            ValueType::MapRef(0),
            actor_b.as_ref(),
            ValueType::MapRef(1),
        ));
        assert!(equivalent_types(
            actor_a.as_ref(),
            ValueType::ListRef(0),
            actor_b.as_ref(),
            ValueType::ListRef(1),
        ));
        assert!(equivalent_types(
            actor_a.as_ref(),
            ValueType::ListRef(1),
            actor_b.as_ref(),
            ValueType::ListRef(0),
        ));
        assert!(!equivalent_types(
            actor_a.as_ref(),
            ValueType::MapRef(0),
            actor_b.as_ref(),
            ValueType::MapRef(0),
        ));
        assert!(!equivalent_types(
            actor_a.as_ref(),
            ValueType::RecordRef(0),
            actor_b.as_ref(),
            ValueType::RecordRef(0),
        ));
    }

    #[test]
    fn validate_reply_handler_signature_covers_scalars_refs_records_context_and_conflicts() {
        let schemas = TypeSchemas {
            records: vec![record(
                "Pair",
                vec![("left", ValueType::Int), ("right", ValueType::StringRef)],
            )],
            lists: vec![ValueType::Int],
            maps: vec![MapSchema {
                key: ValueType::StringRef,
                value: ValueType::Int,
            }],
        };
        let params = |tys: &[ValueType]| -> Vec<(String, ValueType)> {
            tys.iter()
                .enumerate()
                .map(|(i, &ty)| (format!("p{i}"), ty))
                .collect()
        };

        for ty in [
            ValueType::Int,
            ValueType::Bool,
            ValueType::Unit,
            ValueType::Pid,
            ValueType::BytesRef,
            ValueType::StringRef,
            ValueType::ListRef(0),
            ValueType::MapRef(0),
        ] {
            validate_reply_handler_signature(
                Some(ty),
                None,
                false,
                &params(&[
                    ValueType::RequestId,
                    ValueType::Int,
                    ty,
                    ValueType::StringRef,
                ]),
                &[ValueType::StringRef],
                schemas.as_ref(),
            )
            .unwrap();
        }

        validate_reply_handler_signature(
            Some(ValueType::RecordRef(0)),
            None,
            false,
            &params(&[
                ValueType::RequestId,
                ValueType::Int,
                ValueType::Int,
                ValueType::StringRef,
                ValueType::Int,
            ]),
            &[ValueType::Int],
            schemas.as_ref(),
        )
        .unwrap();

        assert!(
            validate_reply_handler_signature(
                None,
                None,
                false,
                &params(&[ValueType::RequestId, ValueType::Int, ValueType::Int]),
                &[],
                schemas.as_ref(),
            )
            .unwrap_err()
            .contains("explicit completion metadata")
        );
        assert!(
            validate_reply_handler_signature(
                Some(ValueType::BytesRef),
                None,
                false,
                &params(&[ValueType::RequestId, ValueType::Int, ValueType::Int]),
                &[],
                schemas.as_ref(),
            )
            .is_err()
        );
        assert!(
            validate_reply_handler_signature(
                Some(ValueType::Int),
                Some(ValueType::Int),
                false,
                &params(&[ValueType::RequestId, ValueType::Int, ValueType::Int]),
                &[],
                schemas.as_ref(),
            )
            .is_err()
        );
        assert!(
            validate_reply_handler_signature(
                Some(ValueType::Int),
                None,
                true,
                &params(&[ValueType::RequestId, ValueType::Int, ValueType::Int]),
                &[],
                schemas.as_ref(),
            )
            .is_err()
        );
        assert!(
            validate_reply_handler_signature(
                Some(ValueType::RequestId),
                None,
                false,
                &params(&[ValueType::RequestId, ValueType::Int, ValueType::RequestId]),
                &[],
                schemas.as_ref(),
            )
            .is_err()
        );
    }

    #[test]
    fn shared_capability_and_handler_metadata_rules_match_boundaries() {
        use crate::{HandlerKind, MAX_CAPABILITY_NAME_BYTES, valid_capability_name};

        assert!(valid_capability_name("io.tcp"));
        assert!(valid_capability_name("port.my-worker_1"));
        assert!(valid_capability_name(
            &"a".repeat(MAX_CAPABILITY_NAME_BYTES)
        ));
        assert!(!valid_capability_name(""));
        assert!(!valid_capability_name(
            &"a".repeat(MAX_CAPABILITY_NAME_BYTES + 1)
        ));
        assert!(!valid_capability_name("io/tcp"));
        assert!(!valid_capability_name("io tcp"));

        let schemas = TypeSchemas::default();
        let down_params = vec![
            ("pid".into(), ValueType::Pid),
            ("reason".into(), ValueType::Int),
        ];
        assert!(
            validate_handler_metadata(
                HandlerMetadataView {
                    kind: HandlerKind::Down,
                    reply: None,
                    completion: None,
                    has_source_parameters: false,
                    parameters: &down_params,
                    context: &[],
                    has_supervisor: false,
                },
                schemas.as_ref(),
            )
            .is_ok()
        );
        assert!(
            validate_handler_metadata(
                HandlerMetadataView {
                    kind: HandlerKind::Down,
                    reply: None,
                    completion: None,
                    has_source_parameters: true,
                    parameters: &down_params,
                    context: &[],
                    has_supervisor: false,
                },
                schemas.as_ref(),
            )
            .is_err()
        );
        assert!(
            validate_handler_metadata(
                HandlerMetadataView {
                    kind: HandlerKind::Supervisor,
                    reply: None,
                    completion: None,
                    has_source_parameters: false,
                    parameters: &[],
                    context: &[],
                    has_supervisor: false,
                },
                schemas.as_ref(),
            )
            .is_err()
        );
        assert!(
            validate_handler_metadata(
                HandlerMetadataView {
                    kind: HandlerKind::Supervisor,
                    reply: None,
                    completion: None,
                    has_source_parameters: false,
                    parameters: &[],
                    context: &[],
                    has_supervisor: true,
                },
                schemas.as_ref(),
            )
            .is_ok()
        );
    }
}
