use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypedValidateError {
    DepthExceeded { requested: usize, limit: usize },
    NodesExceeded { requested: usize, limit: usize },
    BytesExceeded { requested: usize, limit: usize },
    Invalid(&'static str),
    Interrupted(u32),
}

impl TypedValidateError {
    pub(crate) fn as_static_str(self) -> &'static str {
        match self {
            Self::DepthExceeded { .. } => "typed list nesting exceeds limit",
            Self::NodesExceeded { .. } => "typed list node limit exceeded",
            Self::BytesExceeded { .. } => "typed list byte limit exceeded",
            Self::Invalid(msg) => msg,
            Self::Interrupted(_) => "typed list validation interrupted",
        }
    }
}

impl TypedValue {
    /// Iterative byte size calculation (zero recursion risk on deep structures).
    #[cfg(test)]
    pub(crate) fn byte_size(&self) -> usize {
        TypedValueStats::compute(self).byte_size
    }

    #[cfg(test)]
    pub(crate) fn validate_against(
        &self,
        ty: ValueType,
        schemas: SchemaSet<'_>,
        depth: usize,
        nodes: &mut usize,
        total_bytes: &mut usize,
    ) -> Result<(), &'static str> {
        self.validate_against_budget(
            ty,
            schemas,
            depth,
            nodes,
            total_bytes,
            MessageTransferBudget::default(),
        )
    }

    pub(crate) fn validate_against_budget(
        &self,
        ty: ValueType,
        schemas: SchemaSet<'_>,
        depth: usize,
        nodes: &mut usize,
        total_bytes: &mut usize,
        budget: MessageTransferBudget,
    ) -> Result<(), &'static str> {
        self.validate_against_budget_chunked(
            ty,
            schemas,
            depth,
            nodes,
            total_bytes,
            budget,
            &mut || Ok(()),
        )
        .map_err(TypedValidateError::as_static_str)
    }

    /// Iterative, batch-bounded validator preserving exact type, depth, node,
    /// and byte checks while invoking `checkpoint` every `VALIDATE_BATCH_NODES`
    /// inspected nodes so long validations can yield or cancel promptly.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn validate_against_budget_chunked(
        &self,
        ty: ValueType,
        schemas: SchemaSet<'_>,
        initial_depth: usize,
        nodes: &mut usize,
        total_bytes: &mut usize,
        budget: MessageTransferBudget,
        checkpoint: &mut dyn FnMut() -> Result<(), u32>,
    ) -> Result<(), TypedValidateError> {
        let mut stack: Vec<(&TypedValue, ValueType, usize)> = Vec::new();
        stack.push((self, ty, initial_depth));
        let mut batch_nodes = 0usize;

        while let Some((val, cur_ty, depth)) = stack.pop() {
            if batch_nodes >= VALIDATE_BATCH_NODES {
                checkpoint().map_err(TypedValidateError::Interrupted)?;
                batch_nodes = 0;
            }
            batch_nodes += 1;

            if depth > MAX_LIST_DEPTH {
                return Err(TypedValidateError::DepthExceeded {
                    requested: depth,
                    limit: MAX_LIST_DEPTH,
                });
            }
            *nodes = nodes.saturating_add(1);
            if *nodes > budget.max_nodes {
                return Err(TypedValidateError::NodesExceeded {
                    requested: *nodes,
                    limit: budget.max_nodes,
                });
            }

            match (cur_ty, val) {
                (ValueType::Int | ValueType::Float, Self::Int(_)) => {}
                (ValueType::Bool, Self::Bool(_)) => {}
                (ValueType::Bool, Self::Int(v)) if matches!(*v, 0 | 1) => {}
                (ValueType::Unit, Self::Unit) => {}
                (ValueType::Unit, Self::Int(0)) => {}
                (ValueType::Pid, Self::Pid(v)) | (ValueType::Pid, Self::Int(v)) if *v >= 0 => {}
                (
                    ValueType::BytesRef | ValueType::StringRef | ValueType::JsonRef,
                    Self::Buffer(buffer),
                ) if buffer.is_string()
                    == matches!(cur_ty, ValueType::StringRef | ValueType::JsonRef) =>
                {
                    *total_bytes = total_bytes.saturating_add(buffer.data().len());
                    if *total_bytes > budget.max_bytes {
                        return Err(TypedValidateError::BytesExceeded {
                            requested: *total_bytes,
                            limit: budget.max_bytes,
                        });
                    }
                }
                (ValueType::ListRef(idx), Self::IntList(vals)) => {
                    let Some(elem_ty) = schemas.list_element(idx) else {
                        return Err(TypedValidateError::Invalid("invalid typed list schema"));
                    };
                    if elem_ty.is_reference() {
                        if vals.is_empty() {
                            continue;
                        }
                        return Err(TypedValidateError::Invalid(
                            "typed list element type mismatch",
                        ));
                    }
                    *nodes = nodes.saturating_add(vals.len());
                    if *nodes > budget.max_nodes {
                        return Err(TypedValidateError::NodesExceeded {
                            requested: *nodes,
                            limit: budget.max_nodes,
                        });
                    }
                    if !matches!(elem_ty, ValueType::Int | ValueType::Float) {
                        for &v in vals {
                            if batch_nodes >= VALIDATE_BATCH_NODES {
                                checkpoint().map_err(TypedValidateError::Interrupted)?;
                                batch_nodes = 0;
                            }
                            batch_nodes += 1;
                            let ok = match elem_ty {
                                ValueType::Bool => matches!(v, 0 | 1),
                                ValueType::Unit => v == 0,
                                ValueType::Pid => v >= 0,
                                _ => false,
                            };
                            if !ok {
                                return Err(TypedValidateError::Invalid(
                                    "typed list scalar element mismatch",
                                ));
                            }
                        }
                    }
                }
                (ValueType::ListRef(idx), Self::SharedIntList(slice)) => {
                    let Some(elem_ty) = schemas.list_element(idx) else {
                        return Err(TypedValidateError::Invalid("invalid typed list schema"));
                    };
                    let total_elems = slice.data.len() / 8;
                    if slice.data.len() % 8 != 0
                        || slice
                            .start
                            .checked_add(slice.len)
                            .is_none_or(|end| end as usize > total_elems)
                    {
                        return Err(TypedValidateError::Invalid(
                            "typed shared int slice out of bounds",
                        ));
                    }
                    if elem_ty.is_reference() {
                        if slice.is_empty() {
                            continue;
                        }
                        return Err(TypedValidateError::Invalid(
                            "typed list element type mismatch",
                        ));
                    }
                    *nodes = nodes.saturating_add(slice.len());
                    *total_bytes = total_bytes.saturating_add(slice.len().saturating_mul(8));
                    if *nodes > budget.max_nodes {
                        return Err(TypedValidateError::NodesExceeded {
                            requested: *nodes,
                            limit: budget.max_nodes,
                        });
                    }
                    if *total_bytes > budget.max_bytes {
                        return Err(TypedValidateError::BytesExceeded {
                            requested: *total_bytes,
                            limit: budget.max_bytes,
                        });
                    }
                    if !matches!(elem_ty, ValueType::Int | ValueType::Float) {
                        for off in 0..slice.len() {
                            if batch_nodes >= VALIDATE_BATCH_NODES {
                                checkpoint().map_err(TypedValidateError::Interrupted)?;
                                batch_nodes = 0;
                            }
                            batch_nodes += 1;
                            let v = slice.value_at(off);
                            let ok = match elem_ty {
                                ValueType::Bool => matches!(v, 0 | 1),
                                ValueType::Unit => v == 0,
                                ValueType::Pid => v >= 0,
                                _ => false,
                            };
                            if !ok {
                                return Err(TypedValidateError::Invalid(
                                    "typed list scalar element mismatch",
                                ));
                            }
                        }
                    }
                }
                (ValueType::ListRef(idx), Self::List(items)) => {
                    let Some(elem_ty) = schemas.list_element(idx) else {
                        return Err(TypedValidateError::Invalid("invalid typed list schema"));
                    };
                    if depth + 1 > MAX_LIST_DEPTH && !items.is_empty() {
                        return Err(TypedValidateError::DepthExceeded {
                            requested: depth + 1,
                            limit: MAX_LIST_DEPTH,
                        });
                    }
                    for item in items.iter().rev() {
                        stack.push((item, elem_ty, depth + 1));
                    }
                }
                (ValueType::RecordRef(schema), Self::Record(fields)) => {
                    let Some(record) = schemas.records.get(usize::from(schema)) else {
                        return Err(TypedValidateError::Invalid(
                            "invalid record schema in typed list",
                        ));
                    };
                    if fields.len() != record.fields.len() {
                        return Err(TypedValidateError::Invalid(
                            "record field count mismatch in typed list",
                        ));
                    }
                    if depth + 1 > MAX_LIST_DEPTH && !fields.is_empty() {
                        return Err(TypedValidateError::DepthExceeded {
                            requested: depth + 1,
                            limit: MAX_LIST_DEPTH,
                        });
                    }
                    for (field_val, (_, field_ty)) in fields.iter().zip(&record.fields).rev() {
                        stack.push((field_val, *field_ty, depth + 1));
                    }
                }
                (ValueType::MapRef(idx), Self::Map(entries)) => {
                    let Some(&map_schema) = schemas.maps.get(usize::from(idx)) else {
                        return Err(TypedValidateError::Invalid(
                            "invalid map schema in typed payload",
                        ));
                    };
                    if depth + 1 > MAX_LIST_DEPTH && !entries.is_empty() {
                        return Err(TypedValidateError::DepthExceeded {
                            requested: depth + 1,
                            limit: MAX_LIST_DEPTH,
                        });
                    }
                    // Fail fast on upfront lower-bound node count before queueing children.
                    let min_nodes = nodes.saturating_add(entries.len().saturating_mul(2));
                    if min_nodes > budget.max_nodes {
                        return Err(TypedValidateError::NodesExceeded {
                            requested: min_nodes,
                            limit: budget.max_nodes,
                        });
                    }
                    for (k, v) in entries.iter().rev() {
                        stack.push((v, map_schema.value, depth + 1));
                        stack.push((k, map_schema.key, depth + 1));
                    }
                }
                (ValueType::MapRef(idx), Self::SharedScalarMap(shared)) => {
                    let Some(&map_schema) = schemas.maps.get(usize::from(idx)) else {
                        return Err(TypedValidateError::Invalid(
                            "invalid map schema in typed payload",
                        ));
                    };
                    let kind_ok = matches!(
                        (shared.kind, map_schema.key, map_schema.value),
                        (ScalarMapKind::IntInt, ValueType::Int, ValueType::Int)
                            | (ScalarMapKind::IntBool, ValueType::Int, ValueType::Bool)
                    );
                    if !kind_ok {
                        return Err(TypedValidateError::Invalid(
                            "typed list value type mismatch",
                        ));
                    }
                    let len = shared.len as usize;
                    if len > 0 && depth + 1 > MAX_LIST_DEPTH {
                        return Err(TypedValidateError::DepthExceeded {
                            requested: depth + 1,
                            limit: MAX_LIST_DEPTH,
                        });
                    }
                    let next_nodes = nodes.saturating_add(len.saturating_mul(2));
                    if next_nodes > budget.max_nodes {
                        return Err(TypedValidateError::NodesExceeded {
                            requested: next_nodes,
                            limit: budget.max_nodes,
                        });
                    }
                    *nodes = next_nodes;
                }
                _ => {
                    return Err(TypedValidateError::Invalid(
                        "typed list value type mismatch",
                    ));
                }
            }
        }
        Ok(())
    }
    /// Accumulates physical HAMT bytes referenced by `SharedScalarMap` nodes
    /// not already owned by `receiver`, so receiver admission bounds shared
    /// snapshots without double-charging physical memory on fanout.
    pub(crate) fn foreign_shared_map_bytes(&self, receiver: &ResourceAccount) -> u64 {
        let mut total = 0u64;
        let mut stack: Vec<&TypedValue> = Vec::new();
        stack.push(self);
        while let Some(cur) = stack.pop() {
            match cur {
                Self::SharedScalarMap(shared) => {
                    if !shared.is_owned_by(receiver) {
                        total = total.saturating_add(shared.subtree_bytes());
                    }
                }
                Self::List(items) | Self::Record(items) => {
                    for item in items {
                        stack.push(item);
                    }
                }
                Self::Map(entries) => {
                    for (k, v) in entries {
                        stack.push(k);
                        stack.push(v);
                    }
                }
                _ => {}
            }
        }
        total
    }
}
