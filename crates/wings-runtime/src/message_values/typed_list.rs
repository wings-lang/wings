use std::sync::Arc;

use wings_abi::{MAX_LIST_DEPTH, SchemaSet, ValueType};

#[cfg(test)]
use super::DEFAULT_MESSAGE_NODES;
use super::MessageTransferBudget;
use crate::{Reservation, ResourceAccount, ResourceLevel, Resources};

#[cfg(test)]
pub(crate) const MAX_TYPED_LIST_NODES: usize = DEFAULT_MESSAGE_NODES;

#[derive(Clone, Debug)]
pub(crate) enum TypedBuffer {
    Bytes(Vec<u8>),
    String(String),
    Shared(Arc<[u8]>, Option<u32>),
}

impl TypedBuffer {
    pub(crate) fn data(&self) -> &[u8] {
        match self {
            Self::Bytes(data) => data,
            Self::String(text) => text.as_bytes(),
            Self::Shared(data, _) => data,
        }
    }

    fn is_string(&self) -> bool {
        matches!(self, Self::String(_) | Self::Shared(_, Some(_)))
    }
}

impl PartialEq for TypedBuffer {
    fn eq(&self, other: &Self) -> bool {
        self.is_string() == other.is_string() && self.data() == other.data()
    }
}

impl Eq for TypedBuffer {}

#[derive(Clone, Debug)]
pub(crate) struct SharedIntSlice {
    pub(crate) data: Arc<[u8]>,
    pub(crate) start: u32,
    pub(crate) len: u32,
}

impl SharedIntSlice {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len as usize
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub(crate) fn value_at(&self, offset: usize) -> i64 {
        crate::heap::decode_int_slice_at(&self.data, self.start as usize + offset)
    }
}

#[derive(Clone, Debug)]
pub(crate) enum TypedValue {
    Int(i64),
    Bool(bool),
    Unit,
    Pid(i64),
    Buffer(TypedBuffer),
    IntList(Vec<i64>),
    SharedIntList(SharedIntSlice),
    List(Vec<TypedValue>),
    Record(Vec<TypedValue>),
    Map(Vec<(TypedValue, TypedValue)>),
}

impl PartialEq for TypedValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Unit, Self::Unit) => true,
            (Self::Pid(a), Self::Pid(b)) => a == b,
            (Self::Buffer(a), Self::Buffer(b)) => a == b,
            (Self::IntList(a), Self::IntList(b)) => a == b,
            (Self::SharedIntList(a), Self::SharedIntList(b)) => {
                a.len == b.len && (0..a.len()).all(|i| a.value_at(i) == b.value_at(i))
            }
            (Self::IntList(a), Self::SharedIntList(b))
            | (Self::SharedIntList(b), Self::IntList(a)) => {
                a.len() == b.len() && a.iter().enumerate().all(|(i, &v)| v == b.value_at(i))
            }
            (Self::List(a), Self::List(b)) | (Self::Record(a), Self::Record(b)) => a == b,
            (Self::Map(a), Self::Map(b)) => a == b,
            _ => false,
        }
    }
}

impl Eq for TypedValue {}

impl TypedValue {
    pub(crate) fn byte_size(&self) -> usize {
        let own = std::mem::size_of::<Self>();
        match self {
            Self::Int(_) | Self::Bool(_) | Self::Unit | Self::Pid(_) => own,
            Self::Buffer(buffer) => own.saturating_add(buffer.data().len()),
            Self::IntList(v) => own.saturating_add(v.len().saturating_mul(8)),
            Self::SharedIntList(slice) => own.saturating_add(slice.data.len()),
            Self::List(items) | Self::Record(items) => items
                .iter()
                .fold(own, |acc, item| acc.saturating_add(item.byte_size())),
            Self::Map(entries) => entries.iter().fold(own, |acc, (k, v)| {
                acc.saturating_add(k.byte_size())
                    .saturating_add(v.byte_size())
            }),
        }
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
        if depth > MAX_LIST_DEPTH {
            return Err("typed list nesting exceeds limit");
        }
        *nodes = nodes.saturating_add(1);
        if *nodes > budget.max_nodes {
            return Err("typed list node limit exceeded");
        }
        match (ty, self) {
            (ValueType::Int | ValueType::Float, Self::Int(_)) => Ok(()),
            (ValueType::Bool, Self::Bool(_)) => Ok(()),
            (ValueType::Bool, Self::Int(v)) if matches!(*v, 0 | 1) => Ok(()),
            (ValueType::Unit, Self::Unit) => Ok(()),
            (ValueType::Unit, Self::Int(0)) => Ok(()),
            (ValueType::Pid, Self::Pid(v)) | (ValueType::Pid, Self::Int(v)) if *v >= 0 => Ok(()),
            (
                ValueType::BytesRef | ValueType::StringRef | ValueType::JsonRef,
                Self::Buffer(buffer),
            ) if buffer.is_string() == matches!(ty, ValueType::StringRef | ValueType::JsonRef) => {
                *total_bytes = total_bytes.saturating_add(buffer.data().len());
                if *total_bytes > budget.max_bytes {
                    return Err("typed list byte limit exceeded");
                }
                Ok(())
            }
            (ValueType::ListRef(idx), Self::IntList(vals)) => {
                let Some(elem_ty) = schemas.list_element(idx) else {
                    return Err("invalid typed list schema");
                };
                if elem_ty.is_reference() {
                    if vals.is_empty() {
                        return Ok(());
                    }
                    return Err("typed list element type mismatch");
                }
                *nodes = nodes.saturating_add(vals.len());
                if *nodes > budget.max_nodes {
                    return Err("typed list node limit exceeded");
                }
                if !matches!(elem_ty, ValueType::Int | ValueType::Float) {
                    for &v in vals {
                        let ok = match elem_ty {
                            ValueType::Bool => matches!(v, 0 | 1),
                            ValueType::Unit => v == 0,
                            ValueType::Pid => v >= 0,
                            _ => false,
                        };
                        if !ok {
                            return Err("typed list scalar element mismatch");
                        }
                    }
                }
                Ok(())
            }
            (ValueType::ListRef(idx), Self::SharedIntList(slice)) => {
                let Some(elem_ty) = schemas.list_element(idx) else {
                    return Err("invalid typed list schema");
                };
                let total_elems = slice.data.len() / 8;
                if slice.data.len() % 8 != 0
                    || slice
                        .start
                        .checked_add(slice.len)
                        .is_none_or(|end| end as usize > total_elems)
                {
                    return Err("typed shared int slice out of bounds");
                }
                if elem_ty.is_reference() {
                    if slice.is_empty() {
                        return Ok(());
                    }
                    return Err("typed list element type mismatch");
                }
                *nodes = nodes.saturating_add(slice.len());
                *total_bytes = total_bytes.saturating_add(slice.len().saturating_mul(8));
                if *nodes > budget.max_nodes {
                    return Err("typed list node limit exceeded");
                }
                if *total_bytes > budget.max_bytes {
                    return Err("typed list byte limit exceeded");
                }
                if !matches!(elem_ty, ValueType::Int | ValueType::Float) {
                    for off in 0..slice.len() {
                        let v = slice.value_at(off);
                        let ok = match elem_ty {
                            ValueType::Bool => matches!(v, 0 | 1),
                            ValueType::Unit => v == 0,
                            ValueType::Pid => v >= 0,
                            _ => false,
                        };
                        if !ok {
                            return Err("typed list scalar element mismatch");
                        }
                    }
                }
                Ok(())
            }
            (ValueType::ListRef(idx), Self::List(items)) => {
                let Some(elem_ty) = schemas.list_element(idx) else {
                    return Err("invalid typed list schema");
                };
                for item in items {
                    item.validate_against_budget(
                        elem_ty,
                        schemas,
                        depth + 1,
                        nodes,
                        total_bytes,
                        budget,
                    )?;
                }
                Ok(())
            }
            (ValueType::RecordRef(schema), Self::Record(fields)) => {
                let Some(record) = schemas.records.get(usize::from(schema)) else {
                    return Err("invalid record schema in typed list");
                };
                if fields.len() != record.fields.len() {
                    return Err("record field count mismatch in typed list");
                }
                for (val, (_, field_ty)) in fields.iter().zip(&record.fields) {
                    val.validate_against_budget(
                        *field_ty,
                        schemas,
                        depth + 1,
                        nodes,
                        total_bytes,
                        budget,
                    )?;
                }
                Ok(())
            }
            (ValueType::MapRef(idx), Self::Map(entries)) => {
                let Some(&map_schema) = schemas.maps.get(usize::from(idx)) else {
                    return Err("invalid map schema in typed payload");
                };
                for (k, v) in entries {
                    k.validate_against_budget(
                        map_schema.key,
                        schemas,
                        depth + 1,
                        nodes,
                        total_bytes,
                        budget,
                    )?;
                    v.validate_against_budget(
                        map_schema.value,
                        schemas,
                        depth + 1,
                        nodes,
                        total_bytes,
                        budget,
                    )?;
                }
                Ok(())
            }
            _ => Err("typed list value type mismatch"),
        }
    }
}

struct TypedListContents {
    /// `(arg_index, list_value)` sorted by `arg_index`.
    entries: Vec<(u8, TypedValue)>,
    _charge: Reservation,
}

#[derive(Clone)]
enum ListSource {
    Arguments(Arc<TypedListContents>),
    Reply(TypedListReply),
}

#[derive(Clone)]
pub(crate) struct TypedListPayload {
    source: ListSource,
    offset: u8,
}

fn finalize_typed_charge(
    account: &ResourceAccount,
    prepaid: Option<Reservation>,
    total_bytes: u64,
) -> Result<Reservation, String> {
    match prepaid {
        Some(mut charge) => {
            let held = charge.amount().bytes;
            if total_bytes > held {
                let extra = account.reserve(Resources {
                    bytes: total_bytes - held,
                    ..Resources::default()
                })?;
                charge.merge(extra);
            } else if total_bytes < held {
                charge.shrink_bytes(total_bytes);
            }
            Ok(charge)
        }
        None => account
            .reserve(Resources {
                bytes: total_bytes,
                ..Resources::default()
            })
            .map_err(String::from),
    }
}

impl TypedListPayload {
    #[cfg(test)]
    pub(crate) fn from_entries(
        account: &ResourceAccount,
        entries: Vec<(u8, TypedValue)>,
    ) -> Result<Self, String> {
        Self::from_entries_charged(account, entries, None)
    }

    pub(crate) fn from_entries_charged(
        account: &ResourceAccount,
        entries: Vec<(u8, TypedValue)>,
        prepaid: Option<Reservation>,
    ) -> Result<Self, String> {
        let bytes = entries.iter().fold(
            std::mem::size_of::<TypedListContents>() + 128,
            |acc, (_, v)| acc.saturating_add(v.byte_size()),
        );
        let charge = finalize_typed_charge(account, prepaid, bytes as u64)?;
        Ok(Self {
            source: ListSource::Arguments(Arc::new(TypedListContents {
                entries,
                _charge: charge,
            })),
            offset: 0,
        })
    }

    pub(crate) fn shift(&self, offset: usize) -> Self {
        Self {
            source: self.source.clone(),
            offset: self.offset.saturating_add(offset as u8),
        }
    }

    pub(crate) fn get(&self, arg_index: usize) -> Option<&TypedValue> {
        let target = arg_index.checked_sub(usize::from(self.offset))?;
        let key = u8::try_from(target).ok()?;
        match &self.source {
            ListSource::Reply(reply) => (key == 0).then_some(&reply.inner.value),
            ListSource::Arguments(args) => args
                .entries
                .iter()
                .find(|(idx, _)| *idx == key)
                .map(|(_, value)| value),
        }
    }

    pub(crate) fn mask(&self) -> u64 {
        let ListSource::Arguments(args) = &self.source else {
            return 1u64.checked_shl(u32::from(self.offset)).unwrap_or(0);
        };
        args.entries.iter().fold(0u64, |mask, (idx, _)| {
            let shifted = usize::from(*idx) + usize::from(self.offset);
            if shifted < 64 {
                mask | (1u64 << shifted)
            } else {
                mask
            }
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        matches!(&self.source, ListSource::Arguments(args) if args.entries.is_empty())
    }
}

#[derive(Clone)]
pub struct TypedListReply {
    inner: Arc<TypedListReplyContents>,
}

struct TypedListReplyContents {
    value: TypedValue,
    _charge: Reservation,
}

impl TypedListReply {
    pub(crate) fn new(account: &ResourceAccount, value: TypedValue) -> Result<Self, String> {
        Self::new_charged(account, value, None)
    }

    pub(crate) fn new_charged(
        account: &ResourceAccount,
        value: TypedValue,
        prepaid: Option<Reservation>,
    ) -> Result<Self, String> {
        if account.level() != ResourceLevel::Process {
            return Err("typed list reply requires a process account".into());
        }
        let bytes = std::mem::size_of::<TypedListReplyContents>()
            .saturating_add(128)
            .saturating_add(value.byte_size());
        let charge = finalize_typed_charge(account, prepaid, bytes as u64)?;
        Ok(Self {
            inner: Arc::new(TypedListReplyContents {
                value,
                _charge: charge,
            }),
        })
    }

    pub(crate) fn into_payload(self, arg_index: u8) -> TypedListPayload {
        TypedListPayload {
            source: ListSource::Reply(self),
            offset: arg_index,
        }
    }

    pub fn len(&self) -> usize {
        match &self.inner.value {
            TypedValue::IntList(v) => v.len(),
            TypedValue::SharedIntList(s) => s.len(),
            TypedValue::List(v) => v.len(),
            TypedValue::Map(v) => v.len(),
            _ => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl PartialEq for TypedListReply {
    fn eq(&self, other: &Self) -> bool {
        self.inner.value == other.inner.value
    }
}

impl Eq for TypedListReply {}

impl std::fmt::Debug for TypedListReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TypedListReply")
            .field(&self.inner.value)
            .finish()
    }
}
