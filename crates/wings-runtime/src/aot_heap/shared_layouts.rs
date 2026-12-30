use super::*;

pub(crate) struct SharedAotLayouts {
    pub(crate) schemas: Box<[crate::heap::Schema]>,
    pub(super) named: Arc<[NamedLayout]>,
    pub(super) list_schemas: Arc<[wings_abi::ValueType]>,
    pub(super) map_schemas: Arc<[wings_abi::MapSchema]>,
    pub(super) type_schemas: Arc<wings_abi::TypeSchemas>,
    pub(super) init_template: std::sync::OnceLock<Option<crate::heap::InitHeapTemplate>>,
}

impl SharedAotLayouts {
    pub(crate) fn build(schemas: wings_abi::SchemaSet<'_>) -> Result<Arc<Self>, String> {
        if schemas.records.len() > wings_abi::MAX_RECORD_SCHEMAS {
            return Err(format!(
                "record schema count exceeds {}",
                wings_abi::MAX_RECORD_SCHEMAS
            ));
        }
        let mut heap_schemas = Vec::new();
        heap_schemas
            .try_reserve_exact(3 + schemas.records.len())
            .map_err(|_| "shared schema table allocation failed")?;
        let mut empty_fields = [FieldType::Unit; MAX_RECORD_FIELDS];
        empty_fields[0] = FieldType::Unit;
        heap_schemas.push(crate::heap::Schema {
            fields: empty_fields,
            count: 1,
        });
        let mut cons_fields = [FieldType::Unit; MAX_RECORD_FIELDS];
        cons_fields[0] = FieldType::Int;
        cons_fields[1] = FieldType::Ref;
        heap_schemas.push(crate::heap::Schema {
            fields: cons_fields,
            count: 2,
        });
        let mut cons_ref_fields = [FieldType::Unit; MAX_RECORD_FIELDS];
        cons_ref_fields[0] = FieldType::Ref;
        cons_ref_fields[1] = FieldType::Ref;
        heap_schemas.push(crate::heap::Schema {
            fields: cons_ref_fields,
            count: 2,
        });
        let mut named = Vec::new();
        named
            .try_reserve_exact(schemas.records.len())
            .map_err(|_| "named record layout allocation failed")?;
        for record in schemas.records {
            let mut types = [wings_abi::ValueType::Unit; MAX_RECORD_FIELDS];
            let mut fields = [FieldType::Unit; MAX_RECORD_FIELDS];
            let allow_request_id = record.name == "$State" || record.name.starts_with("$Submit$");
            if record.fields.len() > MAX_RECORD_FIELDS
                || record.fields.iter().any(|(_, ty)| {
                    (*ty == wings_abi::ValueType::RequestId && !allow_request_id)
                        || matches!(ty, wings_abi::ValueType::RecordRef(index) if usize::from(*index) >= named.len())
                })
            {
                return Err("invalid named record layout fields".into());
            }
            for (index, (_, ty)) in record.fields.iter().enumerate() {
                types[index] = *ty;
                fields[index] = if ty.is_reference() {
                    FieldType::Ref
                } else {
                    match ty {
                        wings_abi::ValueType::Int
                        | wings_abi::ValueType::Float
                        | wings_abi::ValueType::Pid
                        | wings_abi::ValueType::RequestId => FieldType::Int,
                        wings_abi::ValueType::Bool => FieldType::Bool,
                        _ => FieldType::Unit,
                    }
                };
            }
            let layout_index = heap_schemas.len() as u16;
            heap_schemas.push(crate::heap::Schema {
                fields,
                count: record.fields.len(),
            });
            named.push(NamedLayout {
                layout_index,
                types,
                count: record.fields.len(),
            });
        }
        let type_schemas = Arc::new(wings_abi::TypeSchemas {
            records: schemas.records.to_vec(),
            lists: schemas.lists.to_vec(),
            maps: schemas.maps.to_vec(),
        });
        Ok(Arc::new(Self {
            schemas: heap_schemas.into_boxed_slice(),
            named: Arc::from(named),
            list_schemas: Arc::from(schemas.lists),
            map_schemas: Arc::from(schemas.maps),
            type_schemas,
            init_template: std::sync::OnceLock::new(),
        }))
    }
    pub(crate) fn init_template(&self) -> Option<&crate::heap::InitHeapTemplate> {
        self.init_template.get().and_then(Option::as_ref)
    }

    pub(crate) fn has_init_template_decision(&self) -> bool {
        self.init_template.get().is_some()
    }

    pub(crate) fn set_init_template(
        &self,
        template: Option<crate::heap::InitHeapTemplate>,
    ) -> bool {
        self.init_template.set(template).is_ok()
    }
}
