mod reply;
mod validate;
pub use reply::TypedListReply;
#[cfg(test)]
pub(crate) use validate::TypedValidateError;

use std::sync::Arc;

use wings_abi::{MAX_LIST_DEPTH, SchemaSet, TypeSchemas, ValueType};

#[cfg(test)]
use super::DEFAULT_MESSAGE_NODES;
use super::MessageTransferBudget;
use crate::heap::{HamtNodeRef, SharedBytes};
use crate::{
    Reservation, ResourceAccount, ResourceDimension, ResourceExhaustion, ResourceLevel, Resources,
    RuntimeError,
};

#[cfg(test)]
pub(crate) const MAX_TYPED_LIST_NODES: usize = DEFAULT_MESSAGE_NODES;

/// Maximum typed-value nodes inspected per batch before invoking a preemption /
/// cancellation checkpoint when walking uncached trees.
pub(crate) const VALIDATE_BATCH_NODES: usize = 64;

/// Reusable tree statistics accumulated during typed-value construction so
/// charging (`byte_size`) and same-schema validation run in O(1) without
/// redundant full-tree walks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TypedValueStats {
    /// Logical byte size matching `TypedValue::byte_size()`.
    pub(crate) byte_size: usize,
    /// Total logical typed nodes across this subtree.
    pub(crate) nodes: usize,
    /// Total logical payload bytes counted against `MessageTransferBudget::max_bytes`.
    pub(crate) payload_bytes: usize,
    /// Maximum nesting depth below this root (`0` for scalars, buffers, and empty collections).
    pub(crate) max_depth: usize,
}

impl TypedValueStats {
    /// Computes stats iteratively (bounded stack, never overflows the native stack).
    pub(crate) fn compute(value: &TypedValue) -> Self {
        let own = std::mem::size_of::<TypedValue>();
        let mut stats = Self::default();
        let mut stack: Vec<(&TypedValue, usize)> = Vec::new();
        stack.push((value, 0));
        while let Some((cur, depth)) = stack.pop() {
            if depth > stats.max_depth {
                stats.max_depth = depth;
            }
            stats.nodes = stats.nodes.saturating_add(1);
            match cur {
                TypedValue::Int(_)
                | TypedValue::Bool(_)
                | TypedValue::Unit
                | TypedValue::Pid(_) => {
                    stats.byte_size = stats.byte_size.saturating_add(own);
                }
                TypedValue::Buffer(buffer) => {
                    let len = buffer.data().len();
                    stats.byte_size = stats.byte_size.saturating_add(own.saturating_add(len));
                    stats.payload_bytes = stats.payload_bytes.saturating_add(len);
                }
                TypedValue::IntList(v) => {
                    stats.byte_size = stats
                        .byte_size
                        .saturating_add(own.saturating_add(v.len().saturating_mul(8)));
                    stats.nodes = stats.nodes.saturating_add(v.len());
                }
                TypedValue::SharedIntList(slice) => {
                    stats.byte_size = stats
                        .byte_size
                        .saturating_add(own.saturating_add(slice.data.len()));
                    stats.nodes = stats.nodes.saturating_add(slice.len());
                    stats.payload_bytes = stats
                        .payload_bytes
                        .saturating_add(slice.len().saturating_mul(8));
                }
                TypedValue::List(items) | TypedValue::Record(items) => {
                    stats.byte_size = stats.byte_size.saturating_add(own);
                    for item in items.iter().rev() {
                        stack.push((item, depth + 1));
                    }
                }
                TypedValue::Map(entries) => {
                    stats.byte_size = stats.byte_size.saturating_add(own);
                    for (k, v) in entries.iter().rev() {
                        stack.push((v, depth + 1));
                        stack.push((k, depth + 1));
                    }
                }
                TypedValue::SharedScalarMap(shared) => {
                    stats.byte_size = stats.byte_size.saturating_add(own);
                    let len = shared.len as usize;
                    stats.nodes = stats.nodes.saturating_add(len.saturating_mul(2));
                    if len > 0 && depth + 1 > stats.max_depth {
                        stats.max_depth = depth + 1;
                    }
                }
            }
        }
        stats
    }
}

/// Optional trusted schema tag recorded when a `TypedValue` was constructed and
/// validated against a known source `ValueType` during export.
#[derive(Clone)]
pub(crate) struct TypedOrigin {
    pub(crate) schemas: Arc<TypeSchemas>,
    pub(crate) ty: ValueType,
}

pub(crate) struct TypedListEntry {
    pub(crate) arg_index: u8,
    pub(crate) value: TypedValue,
    pub(crate) stats: TypedValueStats,
    pub(crate) origin: Option<TypedOrigin>,
}

#[derive(Clone, Debug)]
pub(crate) enum TypedBuffer {
    Bytes(Vec<u8>),
    String(String),
    Shared(SharedBytes, Option<u32>),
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
    pub(crate) data: SharedBytes,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ScalarMapKind {
    IntInt,
    IntBool,
}

/// Verified, immutable pure-scalar HAMT root shared across actors via atomic
/// reference counting (`HamtNodeRef`), restricted to `map<int, int>` and
/// `map<int, bool>` with zero actor-local references.
#[derive(Clone, Debug)]
pub(crate) struct SharedScalarMap {
    pub(crate) root: Option<HamtNodeRef>,
    pub(crate) len: u32,
    pub(crate) kind: ScalarMapKind,
}

impl SharedScalarMap {
    #[inline]
    pub(crate) fn subtree_bytes(&self) -> u64 {
        self.root
            .as_ref()
            .map_or(0, |root| u64::from(root.subtree_bytes()))
    }

    #[inline]
    pub(crate) fn is_owned_by(&self, account: &ResourceAccount) -> bool {
        self.root
            .as_ref()
            .is_some_and(|root| root.is_owned_by(account))
    }

    fn eq_shared(&self, other: &Self) -> bool {
        if self.len != other.len || self.kind != other.kind {
            return false;
        }
        match (&self.root, &other.root) {
            (None, None) => true,
            (Some(a), Some(b)) if a.ptr_eq(b) => true,
            (Some(a), Some(b)) => a.visit_all_scalars(&mut |k, v| b.lookup_scalar(k) == Some(v)),
            _ => false,
        }
    }

    fn eq_entries(&self, entries: &[(TypedValue, TypedValue)]) -> bool {
        if self.len as usize != entries.len() {
            return false;
        }
        let Some(root) = &self.root else {
            return entries.is_empty();
        };
        entries.iter().all(|(k, v)| {
            let TypedValue::Int(key) = *k else {
                return false;
            };
            let Some(found) = root.lookup_scalar(key as u64) else {
                return false;
            };
            match (self.kind, v) {
                (ScalarMapKind::IntInt, TypedValue::Int(val)) => found == (*val as u64),
                (ScalarMapKind::IntBool, TypedValue::Bool(val)) => found == u64::from(*val),
                (ScalarMapKind::IntBool, TypedValue::Int(val)) => {
                    matches!(*val, 0 | 1) && found == (*val as u64)
                }
                _ => false,
            }
        })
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
    SharedScalarMap(SharedScalarMap),
}

const _: () = assert!(std::mem::size_of::<TypedValue>() <= 32);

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
            (Self::SharedScalarMap(a), Self::SharedScalarMap(b)) => a.eq_shared(b),
            (Self::SharedScalarMap(a), Self::Map(b)) | (Self::Map(b), Self::SharedScalarMap(a)) => {
                a.eq_entries(b)
            }
            _ => false,
        }
    }
}

impl Eq for TypedValue {}

/// Structured error returned by typed-value validation so callers can report
/// exact resource limits, requested amounts, and ceilings.
struct TypedListContents {
    /// Entries sorted by `arg_index`, carrying precomputed stats and optional verified origin.
    entries: Vec<TypedListEntry>,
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

#[allow(clippy::too_many_arguments)]
fn validate_with_cached_stats(
    value: &TypedValue,
    stats: TypedValueStats,
    origin: Option<&TypedOrigin>,
    target_ty: ValueType,
    target_schemas: SchemaSet<'_>,
    nodes: &mut usize,
    total_bytes: &mut usize,
    budget: MessageTransferBudget,
) -> Result<(), &'static str> {
    if let Some(origin) = origin
        && wings_abi::equivalent_types(
            SchemaSet::new(
                &origin.schemas.records,
                &origin.schemas.lists,
                &origin.schemas.maps,
            ),
            origin.ty,
            target_schemas,
            target_ty,
        )
    {
        if stats.max_depth > MAX_LIST_DEPTH {
            return Err("typed list nesting exceeds limit");
        }
        let next_nodes = nodes.saturating_add(stats.nodes);
        if next_nodes > budget.max_nodes {
            return Err("typed list node limit exceeded");
        }
        let next_bytes = total_bytes.saturating_add(stats.payload_bytes);
        if next_bytes > budget.max_bytes {
            return Err("typed list byte limit exceeded");
        }
        *nodes = next_nodes;
        *total_bytes = next_bytes;
        return Ok(());
    }
    value.validate_against_budget(target_ty, target_schemas, 0, nodes, total_bytes, budget)
}

impl TypedListPayload {
    #[cfg(test)]
    pub(crate) fn from_entries(
        account: &ResourceAccount,
        entries: Vec<(u8, TypedValue)>,
    ) -> Result<Self, String> {
        Self::from_entries_charged(account, entries, None)
    }

    #[cfg(test)]
    pub(crate) fn from_entries_charged(
        account: &ResourceAccount,
        entries: Vec<(u8, TypedValue)>,
        prepaid: Option<Reservation>,
    ) -> Result<Self, String> {
        let wrapped = entries
            .into_iter()
            .map(|(arg_index, value)| {
                let stats = TypedValueStats::compute(&value);
                TypedListEntry {
                    arg_index,
                    value,
                    stats,
                    origin: None,
                }
            })
            .collect();
        Self::from_entries_with_stats(account, wrapped, prepaid)
    }

    /// Constructs a payload using stats already accumulated during chunked
    /// export, avoiding a redundant full-tree `byte_size()` traversal.
    pub(crate) fn from_entries_with_stats(
        account: &ResourceAccount,
        entries: Vec<TypedListEntry>,
        prepaid: Option<Reservation>,
    ) -> Result<Self, String> {
        let bytes = entries.iter().fold(
            std::mem::size_of::<TypedListContents>() + 128,
            |acc, entry| acc.saturating_add(entry.stats.byte_size),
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

    pub(crate) fn contains_arg(&self, arg_index: usize) -> bool {
        self.get(arg_index).is_some()
    }

    pub(crate) fn get(&self, arg_index: usize) -> Option<&TypedValue> {
        let target = arg_index.checked_sub(usize::from(self.offset))?;
        let key = u8::try_from(target).ok()?;
        match &self.source {
            ListSource::Reply(reply) => (key == 0).then_some(&reply.inner.value),
            ListSource::Arguments(args) => args
                .entries
                .iter()
                .find(|entry| entry.arg_index == key)
                .map(|entry| &entry.value),
        }
    }

    pub(crate) fn validate_arg_against_budget(
        &self,
        arg_index: usize,
        target_ty: ValueType,
        target_schemas: SchemaSet<'_>,
        nodes: &mut usize,
        total_bytes: &mut usize,
        budget: MessageTransferBudget,
    ) -> Result<(), &'static str> {
        let Some(target) = arg_index.checked_sub(usize::from(self.offset)) else {
            return Err("reference payload mismatch");
        };
        let Ok(key) = u8::try_from(target) else {
            return Err("reference payload mismatch");
        };
        match &self.source {
            ListSource::Reply(reply) => {
                if key != 0 {
                    return Err("reference payload mismatch");
                }
                validate_with_cached_stats(
                    &reply.inner.value,
                    reply.inner.stats,
                    reply.inner.origin.as_ref(),
                    target_ty,
                    target_schemas,
                    nodes,
                    total_bytes,
                    budget,
                )
            }
            ListSource::Arguments(args) => {
                let Some(entry) = args.entries.iter().find(|entry| entry.arg_index == key) else {
                    return Err("reference payload mismatch");
                };
                validate_with_cached_stats(
                    &entry.value,
                    entry.stats,
                    entry.origin.as_ref(),
                    target_ty,
                    target_schemas,
                    nodes,
                    total_bytes,
                    budget,
                )
            }
        }
    }

    pub(crate) fn mask(&self) -> u64 {
        let ListSource::Arguments(args) = &self.source else {
            return 1u64.checked_shl(u32::from(self.offset)).unwrap_or(0);
        };
        args.entries.iter().fold(0u64, |mask, entry| {
            let shifted = usize::from(entry.arg_index) + usize::from(self.offset);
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

    /// Verifies that `receiver` has sufficient process byte headroom to admit
    /// any foreign `SharedScalarMap` physical subtrees carried by this payload.
    pub(crate) fn check_receiver_admission(
        &self,
        receiver: &ResourceAccount,
    ) -> Result<(), RuntimeError> {
        let foreign_bytes = match &self.source {
            ListSource::Reply(reply) => reply.inner.value.foreign_shared_map_bytes(receiver),
            ListSource::Arguments(args) => args.entries.iter().fold(0u64, |acc, entry| {
                acc.saturating_add(entry.value.foreign_shared_map_bytes(receiver))
            }),
        };
        if foreign_bytes == 0 {
            return Ok(());
        }
        let used = receiver.used().bytes;
        let limit = receiver.limit().bytes;
        if used.saturating_add(foreign_bytes) > limit {
            return Err(RuntimeError::ResourceExhausted(ResourceExhaustion::new(
                receiver.level(),
                ResourceDimension::Bytes,
                foreign_bytes,
                limit,
                Some(used),
            )));
        }
        Ok(())
    }
}
