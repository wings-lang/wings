//! Managed AOT heap bridge between compiled actor code and the per-process
//! non-moving mark-sweep GC (`HeapContext`, records, lists, bytes, maps, JSON).

use std::alloc::{Layout, alloc};
use std::sync::Arc;

use wings_abi::{
    MAX_RECORD_FIELDS, MAX_SHADOW_ROOTS, STATUS_EMPTY_LIST, STATUS_HEAP_EXHAUSTED,
    STATUS_INVALID_CONTROL, STATUS_INVALID_ROOT, STATUS_OK, STATUS_REPLY_REJECTED, ScalarContext,
    ShadowFrame,
};

use crate::message_values::{
    BytePayload, DEFAULT_MESSAGE_BYTES, ListPayload, MessageTransferBudget,
};
use crate::{
    FieldType, HeapRef, HeapStats, RecordHeap, RecordLayout, RecordReply, RecordValue,
    ResourceAccount, Resources, ShadowRoots,
};

pub(crate) struct SharedAotLayouts {
    pub(crate) schemas: Box<[crate::heap::Schema]>,
    named: Arc<[NamedLayout]>,
    list_schemas: Arc<[wings_abi::ValueType]>,
    map_schemas: Arc<[wings_abi::MapSchema]>,
    type_schemas: Arc<wings_abi::TypeSchemas>,
    init_template: std::sync::OnceLock<Option<crate::heap::InitHeapTemplate>>,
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

pub(crate) const MAX_BYTE_UNDOS: usize = 4;

#[derive(Clone, Copy)]
struct ByteUndo {
    encoded: u64,
    offset: u32,
    width: u8,
    saved: [u8; 8],
}

impl ByteUndo {
    const EMPTY: Self = Self {
        encoded: 0,
        offset: 0,
        width: 0,
        saved: [0; 8],
    };
}

struct ByteUndoBuf {
    entries: Box<[ByteUndo; MAX_BYTE_UNDOS]>,
    _charge: crate::Reservation,
}

/// Cold side storage for `AotHeap` fields rarely used by idle actors:
/// multi-parameter incoming roots, in-place byte undo journal, map iteration
/// cache, non-default transfer budget, and fault message.
struct AotHeapCold {
    incoming: Option<Box<[u64; 64]>>,
    byte_undos: Option<ByteUndoBuf>,
    byte_undo_len: u8,
    fault_message: Option<Box<str>>,
    map_iter: Option<Box<map_ops::MapWindow>>,
    lookup: Option<(u64, u64, u64)>,
    query: Option<json_query::QueryCache>,
    transfer_budget: MessageTransferBudget,
    _charge: crate::Reservation,
}

impl AotHeapCold {
    #[inline]
    fn has_transient_state(&self) -> bool {
        self.incoming.is_some()
            || self.byte_undos.is_some()
            || self.byte_undo_len != 0
            || self.fault_message.is_some()
            || self.map_iter.is_some()
            || self.lookup.is_some()
            || self.query.is_some()
    }
}

pub(crate) struct AotHeap {
    heap: RecordHeap,
    roots: ShadowRoots,
    /// Encoded `HeapRef` (`0` = none), 8 B instead of `Option<HeapRef>` (24 B).
    cached_empty_list: u64,
    /// Encoded `HeapRef` (`0` = none), 8 B instead of `Option<HeapRef>` (24 B).
    committed: u64,
    incoming_mask: u64,
    single_incoming: u64,
    cold: Option<Box<AotHeapCold>>,
}

const _: () = assert!(std::mem::size_of::<AotHeap>() <= 256);

impl AotHeap {
    const METADATA_BYTES: u64 = (std::mem::size_of::<Self>()
        - std::mem::size_of::<RecordHeap>()
        - std::mem::size_of::<ShadowRoots>()) as u64;
}

impl Drop for AotHeap {
    fn drop(&mut self) {
        if let Some(cold) = self.cold.as_deref_mut()
            && cold.incoming.take().is_some()
        {
            self.heap
                .account
                .refund_bytes(std::mem::size_of::<[u64; 64]>() as u64);
        }
        if !self.heap.is_parked() {
            self.heap.account.refund_bytes(Self::METADATA_BYTES);
        }
    }
}

mod bytes_ops;
mod collect;
mod context;
mod encoding;
mod format;
mod hibernate;
mod json_codec;
mod json_index;
mod json_ops;
mod json_query;
#[cfg(test)]
mod json_tests;
mod map_ops;
mod ops;
mod record_transfer;
mod shared_transfer;
mod strings;
#[cfg(test)]
mod tests;
mod text_ops;
mod transfer;
mod typed_map;
mod typed_transfer;

pub(crate) use bytes_ops::allocate_host_bytes;
use context::HeapContext;
pub(crate) use ops::heap_call;
pub(crate) use record_transfer::export_record_reply;
#[cfg(test)]
pub(crate) use transfer::export_bytes;
#[cfg(test)]
pub(crate) use transfer::import_arguments;
pub(crate) use transfer::{
    export_buffers, export_buffers_with_limit, export_lists, import_arguments_typed,
    import_single_shared_bytes, import_single_shared_int_list,
};
#[cfg(test)]
pub(crate) use typed_map::export_typed_map_root;
pub(crate) use typed_map::export_typed_map_root_charged;
#[cfg(test)]
pub(crate) use typed_transfer::export_typed_list_root;
pub(crate) use typed_transfer::export_typed_list_root_charged;

#[derive(Clone, Copy)]
struct NamedLayout {
    layout_index: u16,
    types: [wings_abi::ValueType; MAX_RECORD_FIELDS],
    count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ShadowRootError {
    Invalid,
    Exhausted,
    #[cfg(test)]
    Quota,
}

impl AotHeap {
    #[cfg(feature = "transfer-probe")]
    pub(crate) fn overflow_snapshot(&self) -> crate::OverflowSnapshot {
        self.heap.overflow_snapshot()
    }

    #[cfg(feature = "transfer-probe")]
    pub(crate) fn spare_buffer_count(&self) -> usize {
        self.heap.spare_buffer_count()
    }

    pub(crate) fn park(&mut self) -> Option<Box<crate::heap::DormantHeap>> {
        if self.incoming_mask != 0
            || self.committed == 0
            || self
                .cold
                .as_deref()
                .is_some_and(AotHeapCold::has_transient_state)
        {
            return None;
        }
        // Non-default transfer budgets are re-applied from `MailboxShared` on resume.
        let saved_budget = self.cold.take().map(|c| c.transfer_budget);
        let parked = self
            .heap
            .park(&mut self.roots, self.committed, self.cached_empty_list);
        if parked.is_none()
            && let Some(budget) = saved_budget
        {
            let _ = self.set_transfer_budget(budget);
        }
        parked
    }

    pub(crate) fn resume(
        parked: &mut crate::heap::DormantHeap,
        account: &ResourceAccount,
        layouts: &Arc<SharedAotLayouts>,
    ) -> Result<Box<Self>, &'static str> {
        let (heap, roots, committed, cached_empty_list) = parked.restore(account, layouts)?;
        crate::heap::try_box(Self {
            heap,
            roots,
            committed,
            cached_empty_list,
            incoming_mask: 0,
            single_incoming: 0,
            cold: None,
        })
    }

    /// Materializes a heap from a shared initial-state template.
    ///
    /// On error, the full `template.prepaid_bytes()` charge is refunded to
    /// `account`; on success the returned heap owns that charge.
    pub(crate) fn materialize_template(
        template: &crate::heap::InitHeapTemplate,
        account: &ResourceAccount,
        layouts: &Arc<SharedAotLayouts>,
        max_capacity: usize,
    ) -> Result<Box<Self>, &'static str> {
        let (heap, roots, committed, cached_empty_list) =
            match template.materialize(account, layouts, max_capacity) {
                Ok(parts) => parts,
                Err(err) => {
                    account.refund_bytes(template.prepaid_bytes());
                    return Err(err);
                }
            };
        // SAFETY: `size_of::<AotHeap>() > 0`.
        let pointer = unsafe { alloc(Layout::new::<Self>()) }.cast::<Self>();
        if pointer.is_null() {
            drop(heap);
            drop(roots);
            account.refund_bytes(Self::METADATA_BYTES);
            return Err("AOT heap control allocation failed");
        }
        // SAFETY: `pointer` is non-null, aligned, and exclusively owned for `Layout::new::<Self>()`.
        unsafe {
            pointer.write(Self {
                heap,
                roots,
                committed,
                cached_empty_list,
                incoming_mask: 0,
                single_incoming: 0,
                cold: None,
            });
            Ok(Box::from_raw(pointer))
        }
    }

    #[inline]
    pub(crate) fn transfer_budget(&self) -> MessageTransferBudget {
        self.cold
            .as_deref()
            .map_or_else(MessageTransferBudget::default, |c| c.transfer_budget)
    }

    pub(crate) fn set_transfer_budget(
        &mut self,
        budget: MessageTransferBudget,
    ) -> Result<(), &'static str> {
        if budget == MessageTransferBudget::default() {
            if let Some(cold) = self.cold.as_deref_mut() {
                cold.transfer_budget = budget;
                self.prune_cold_if_empty();
            }
            return Ok(());
        }
        let cold = self
            .try_ensure_cold()
            .map_err(|_| "heap exhausted configuring transfer budget")?;
        cold.transfer_budget = budget;
        Ok(())
    }

    #[inline]
    pub(crate) fn account(&self) -> &ResourceAccount {
        &self.heap.account
    }

    #[inline]
    fn named_layouts(&self) -> &[NamedLayout] {
        &self.heap.shared_layouts().named
    }

    #[inline]
    pub(crate) fn list_schemas(&self) -> &[wings_abi::ValueType] {
        &self.heap.shared_layouts().list_schemas
    }

    #[inline]
    fn map_schemas(&self) -> &[wings_abi::MapSchema] {
        &self.heap.shared_layouts().map_schemas
    }

    #[inline]
    pub(crate) fn shared_type_schemas(&self) -> Arc<wings_abi::TypeSchemas> {
        Arc::clone(&self.heap.shared_layouts().type_schemas)
    }

    #[inline]
    pub(super) fn committed_ref(&self) -> Option<HeapRef> {
        (self.committed != 0).then(|| self.heap.decode_reference(self.committed))
    }

    #[inline]
    pub(super) fn set_committed_ref(&mut self, reference: Option<HeapRef>) -> Option<HeapRef> {
        let prev = self.committed_ref();
        self.committed = reference.map_or(0, HeapRef::encoded);
        prev
    }

    #[inline]
    pub(super) fn cached_empty_list_ref(&self) -> Option<HeapRef> {
        (self.cached_empty_list != 0).then(|| self.heap.decode_reference(self.cached_empty_list))
    }

    #[inline]
    pub(super) fn set_cached_empty_list_ref(&mut self, reference: Option<HeapRef>) {
        self.cached_empty_list = reference.map_or(0, HeapRef::encoded);
    }

    #[inline]
    pub(super) fn byte_undo_len(&self) -> usize {
        self.cold
            .as_deref()
            .map_or(0, |c| usize::from(c.byte_undo_len))
    }

    #[inline]
    pub(super) fn set_fault_message(&mut self, message: Box<str>) {
        if let Ok(cold) = self.try_ensure_cold() {
            cold.fault_message = Some(message);
        }
    }

    fn try_ensure_cold(&mut self) -> Result<&mut AotHeapCold, u32> {
        if self.cold.is_none() {
            let charge = self
                .heap
                .account
                .reserve_bytes(std::mem::size_of::<AotHeapCold>() as u64)
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
            let boxed = crate::heap::try_box(AotHeapCold {
                incoming: None,
                byte_undos: None,
                byte_undo_len: 0,
                fault_message: None,
                map_iter: None,
                lookup: None,
                query: None,
                transfer_budget: MessageTransferBudget::default(),
                _charge: charge,
            })
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
            self.cold = Some(boxed);
        }
        Ok(self.cold.as_deref_mut().expect("cold initialized"))
    }

    #[inline]
    fn prune_cold_if_empty(&mut self) {
        if self.cold.as_deref().is_some_and(|c| {
            !c.has_transient_state() && c.transfer_budget == MessageTransferBudget::default()
        }) {
            self.cold = None;
        }
    }

    pub(crate) fn byte_state_snapshot(&self) -> Option<crate::ByteStateSnapshot> {
        let bytes = self.heap.bytes(self.committed_ref()?).ok()?;
        let mut prefix = [0; 32];
        let count = bytes.len().min(prefix.len());
        prefix[..count].copy_from_slice(&bytes[..count]);
        Some(crate::ByteStateSnapshot {
            length: bytes.len(),
            prefix,
        })
    }

    #[cfg(test)]
    pub(crate) fn new(account: &ResourceAccount, capacity: usize) -> Result<Box<Self>, String> {
        Self::new_with_records(account, capacity, &[])
    }

    #[cfg(test)]
    pub(crate) fn new_with_records(
        account: &ResourceAccount,
        capacity: usize,
        records: &[wings_abi::RecordSchema],
    ) -> Result<Box<Self>, String> {
        let shared = SharedAotLayouts::build(wings_abi::SchemaSet::records_only(records))?;
        Self::new_with_shared_layouts(account, capacity, &shared)
    }

    pub(crate) fn new_with_shared_layouts(
        account: &ResourceAccount,
        capacity: usize,
        shared: &Arc<SharedAotLayouts>,
    ) -> Result<Box<Self>, String> {
        let initial_cap = capacity.min(2);
        let heap =
            RecordHeap::new_elastic_shared(account, initial_cap, capacity, Arc::clone(shared))?;
        let metadata = account.reserve(Resources {
            bytes: Self::METADATA_BYTES,
            ..Resources::default()
        })?;
        let roots = ShadowRoots::with_state_root(&heap)?;
        // SAFETY: `size_of::<AotHeap>() > 0`.
        let pointer = unsafe { alloc(Layout::new::<Self>()) }.cast::<Self>();
        if pointer.is_null() {
            return Err("AOT heap control allocation failed".into());
        }
        let _ = metadata.into_raw_bytes();
        // SAFETY: `pointer` is non-null, aligned, and exclusively owned for `Layout::new::<Self>()`.
        unsafe {
            pointer.write(Self {
                heap,
                roots,
                cached_empty_list: 0,
                committed: 0,
                incoming_mask: 0,
                single_incoming: 0,
                cold: None,
            });
            Ok(Box::from_raw(pointer))
        }
    }

    pub(crate) fn ensure_incoming(&mut self) -> Result<&mut [u64; 64], u32> {
        if self
            .cold
            .as_deref()
            .is_none_or(|cold| cold.incoming.is_none())
        {
            let _ = self.try_ensure_cold()?;
            let charge = match self
                .heap
                .account
                .reserve_bytes(std::mem::size_of::<[u64; 64]>() as u64)
            {
                Ok(charge) => charge,
                Err(_) => {
                    self.prune_cold_if_empty();
                    return Err(STATUS_HEAP_EXHAUSTED);
                }
            };
            let layout = Layout::new::<[u64; 64]>();
            // SAFETY: `Layout::new::<[u64; 64]>()` has non-zero size (512 B).
            let pointer = unsafe { alloc(layout) }.cast::<[u64; 64]>();
            if pointer.is_null() {
                drop(charge);
                self.prune_cold_if_empty();
                return Err(STATUS_HEAP_EXHAUSTED);
            }
            let _ = charge.into_raw_bytes();
            // SAFETY: `pointer` is non-null, aligned, and uniquely owned for `Layout::new::<[u64; 64]>()`.
            let boxed = unsafe {
                pointer.write([0; 64]);
                Box::from_raw(pointer)
            };
            self.cold.as_deref_mut().expect("cold initialized").incoming = Some(boxed);
        }
        Ok(self
            .cold
            .as_deref_mut()
            .and_then(|c| c.incoming.as_deref_mut())
            .expect("incoming initialized"))
    }

    pub(crate) fn take_fault_message(&mut self) -> Option<Box<str>> {
        let msg = self
            .cold
            .as_deref_mut()
            .and_then(|c| c.fault_message.take());
        self.prune_cold_if_empty();
        msg
    }

    pub(crate) fn clear_fault_message(&mut self) {
        if let Some(cold) = self.cold.as_deref_mut() {
            cold.fault_message = None;
        }
        self.prune_cold_if_empty();
    }

    #[inline]
    pub(crate) fn named_layout(&self, index: usize) -> Option<RecordLayout> {
        self.heap
            .shared_layouts()
            .named
            .get(index)
            .map(|named| self.heap.layout_for_index(named.layout_index))
    }

    #[inline]
    pub(crate) fn sync_to_context(&mut self, context: &mut ScalarContext) {
        let (slots, free_bits, capacity, free_hint) = self.heap.inline_state_raw();
        context.heap_slots = slots;
        context.heap_free_bits = free_bits;
        context.heap_capacity = capacity;
        context.heap_free_hint = free_hint;
        context.heap_inline_allocs = 0;
        context.heap_inline_reuses = 0;
        context.heap_empty_list = self.valid_cached_empty_list().map_or(0, HeapRef::encoded);
    }

    #[inline]
    pub(crate) fn sync_from_context(&mut self, context: &mut ScalarContext) {
        #[cfg(feature = "transfer-probe")]
        if context.heap_inline_reuses != 0 {
            crate::heap::slot_probe::record_inplace_reuses(u64::from(context.heap_inline_reuses));
            context.heap_inline_reuses = 0;
        }
        if context.heap_inline_allocs != 0 {
            self.heap
                .commit_inline_allocs(context.heap_free_hint, context.heap_inline_allocs);
            context.heap_inline_allocs = 0;
        }
    }

    #[inline]
    pub(crate) unsafe fn sync_from_context_ptr(context: &mut ScalarContext) {
        #[cfg(feature = "transfer-probe")]
        let pending = context.heap_inline_allocs != 0 || context.heap_inline_reuses != 0;
        #[cfg(not(feature = "transfer-probe"))]
        let pending = context.heap_inline_allocs != 0;
        if !pending {
            return;
        }
        // SAFETY: Caller guarantees non-null `heap_data` points to an exclusively owned `AotHeap`.
        if let Some(heap) = unsafe { context.heap_data.cast::<Self>().as_mut() } {
            heap.sync_from_context(context);
        }
    }

    #[inline]
    pub(crate) unsafe fn sync_to_context_ptr(context: &mut ScalarContext) {
        // SAFETY: Caller guarantees non-null `heap_data` points to an exclusively owned `AotHeap`.
        if let Some(heap) = unsafe { context.heap_data.cast::<Self>().as_mut() } {
            heap.sync_to_context(context);
        }
    }

    pub(crate) fn stats(&self) -> HeapStats {
        self.heap.stats()
    }

    pub(crate) fn charge_breakdown(&self) -> crate::HeapChargeBreakdown {
        self.heap.charge_breakdown()
    }

    pub(crate) fn committed_bytes_len(&self) -> Option<usize> {
        let reference = self.committed_ref()?;
        self.heap.bytes(reference).ok().map(<[u8]>::len)
    }

    pub(crate) fn commit_list(&mut self, encoded: i64) -> Result<(), String> {
        let reference = self.list_reference(encoded as u64)?;
        self.heap.pin_shared(reference);
        if self.set_committed_ref(Some(reference)) != Some(reference) {
            self.heap.mark_hibernate_needed();
        }
        Ok(())
    }

    pub(crate) fn commit_typed(
        &mut self,
        ty: wings_abi::ValueType,
        encoded: i64,
    ) -> Result<(), String> {
        if let wings_abi::ValueType::RecordRef(_) = ty {
            let reference = self
                .typed_reference(ty, encoded)
                .map_err(|_| "invalid named record state")?;
            self.heap.pin_shared(reference);
            let previous = self.set_committed_ref(Some(reference));
            if let Some(old_ref) = previous
                && old_ref != reference
            {
                self.heap.mark_hibernate_needed();
                if self.incoming_mask == 0 && self.roots.is_empty() {
                    self.heap.try_recycle_sole_leaf(old_ref, reference);
                    self.refresh_cached_handles();
                }
            }
            Ok(())
        } else if matches!(
            ty,
            wings_abi::ValueType::StringRef | wings_abi::ValueType::JsonRef
        ) {
            let reference = self.heap.import_reference(encoded as u64)?;
            self.heap.string_bytes(reference)?;
            self.heap.shrink_string_slack(reference);
            self.heap.pin_shared(reference);
            let previous = self.set_committed_ref(Some(reference));
            if let Some(old_ref) = previous
                && old_ref != reference
            {
                self.heap.mark_hibernate_needed();
                if self.incoming_mask == 0 && self.roots.is_empty() {
                    self.heap.try_recycle_sole_leaf(old_ref, reference);
                    self.refresh_cached_handles();
                }
            }
            Ok(())
        } else if ty == wings_abi::ValueType::BytesRef {
            let reference = self.heap.import_reference(encoded as u64)?;
            self.heap.bytes(reference)?;
            let previous = self.set_committed_ref(Some(reference));
            if let Some(old_ref) = previous
                && old_ref != reference
            {
                self.heap.mark_hibernate_needed();
                if self.incoming_mask == 0 && self.roots.is_empty() {
                    self.heap.try_recycle_sole_leaf(old_ref, reference);
                    self.refresh_cached_handles();
                }
            }
            Ok(())
        } else if ty.is_map() {
            let reference = self.heap.import_reference(encoded as u64)?;
            self.heap.map(reference)?;
            self.heap.pin_shared(reference);
            if self.set_committed_ref(Some(reference)) != Some(reference) {
                self.heap.mark_hibernate_needed();
            }
            Ok(())
        } else if ty.is_list() {
            self.commit_list(encoded)
        } else {
            Err("invalid heap state type".into())
        }
    }

    fn typed_reference(&self, ty: wings_abi::ValueType, encoded: i64) -> Result<HeapRef, u32> {
        let reference = self
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let valid = match ty {
            wings_abi::ValueType::ListRef(_) => {
                return self
                    .list_reference(encoded as u64)
                    .map_err(|_| STATUS_INVALID_ROOT);
            }
            wings_abi::ValueType::BytesRef => self.heap.bytes(reference).map(|_| true),
            wings_abi::ValueType::StringRef | wings_abi::ValueType::JsonRef => {
                self.heap.string_bytes(reference).map(|_| true)
            }
            wings_abi::ValueType::MapRef(_) => self.heap.map(reference).map(|_| true),
            wings_abi::ValueType::RecordRef(index) => self.heap.has_layout(
                reference,
                self.named_layout(usize::from(index))
                    .ok_or(STATUS_INVALID_ROOT)?,
            ),
            _ => return Err(STATUS_INVALID_ROOT),
        }
        .map_err(|_| STATUS_INVALID_ROOT)?;
        if valid {
            Ok(reference)
        } else {
            Err(STATUS_INVALID_ROOT)
        }
    }

    fn list_reference(&self, encoded: u64) -> Result<HeapRef, String> {
        let reference = self.heap.import_reference(encoded)?;
        if !self
            .heap
            .has_layout(reference, self.heap.layout_for_index(0))?
            && !self
                .heap
                .has_layout(reference, self.heap.layout_for_index(1))?
            && !self
                .heap
                .has_layout(reference, self.heap.layout_for_index(2))?
            && self.heap.int_slice_view(reference)?.is_none()
        {
            return Err("expected a list node".into());
        }
        Ok(reference)
    }

    pub(super) unsafe fn gather_roots_into(
        &self,
        mut frame: *const ShadowFrame,
        references: &mut [std::mem::MaybeUninit<u64>; MAX_SHADOW_ROOTS + 65],
    ) -> Result<usize, ShadowRootError> {
        let mut count = 0;
        let mut depth = 0;
        let mut slow = frame;
        let mut advance_slow = false;
        while !frame.is_null() {
            // SAFETY: Caller guarantees `frame` is null or a valid `ShadowFrame` chain.
            let current = unsafe { &*frame };
            if current.count > MAX_SHADOW_ROOTS || (current.count != 0 && current.slots.is_null()) {
                return Err(ShadowRootError::Invalid);
            }
            if current.previous == frame {
                return Err(ShadowRootError::Invalid);
            }
            if depth == MAX_SHADOW_ROOTS || current.count > MAX_SHADOW_ROOTS - count {
                return Err(ShadowRootError::Exhausted);
            }
            for index in 0..current.count {
                // SAFETY: Non-null `current.slots` holds at least `current.count` initialized `u64`s.
                let encoded = unsafe { *current.slots.add(index) };
                self.heap
                    .import_reference(encoded)
                    .map_err(|_| ShadowRootError::Invalid)?;
                references[count].write(encoded);
                count += 1;
            }
            depth += 1;
            frame = current.previous;
            if advance_slow {
                // SAFETY: `slow` only visits non-null nodes previously validated by `frame`.
                slow = unsafe { (*slow).previous };
                if !frame.is_null() && slow == frame {
                    return Err(ShadowRootError::Invalid);
                }
            }
            advance_slow = !advance_slow;
        }
        if let Some(committed) = self.committed_ref() {
            let encoded = committed.encoded();
            self.heap
                .import_reference(encoded)
                .map_err(|_| ShadowRootError::Invalid)?;
            references[count].write(encoded);
            count += 1;
        }
        let mut incoming_bits = self.incoming_mask;
        if incoming_bits != 0 {
            let incoming_table = self.cold.as_deref().and_then(|c| c.incoming.as_deref());
            while incoming_bits != 0 {
                let slot = incoming_bits.trailing_zeros() as usize;
                incoming_bits &= incoming_bits - 1;
                let encoded = incoming_table.map_or(self.single_incoming, |slots| slots[slot]);
                if encoded != 0 {
                    self.heap
                        .import_reference(encoded)
                        .map_err(|_| ShadowRootError::Invalid)?;
                    references[count].write(encoded);
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    #[cfg(test)]
    unsafe fn prepare_roots_checked(
        &mut self,
        frame: *const ShadowFrame,
    ) -> Result<(), ShadowRootError> {
        let mut references: [std::mem::MaybeUninit<u64>; MAX_SHADOW_ROOTS + 65] =
            [const { std::mem::MaybeUninit::uninit() }; MAX_SHADOW_ROOTS + 65];
        // SAFETY: Caller passes null or a valid `ShadowFrame` chain.
        let count = unsafe { self.gather_roots_into(frame, &mut references) }?;
        // SAFETY: `gather_roots_into` initialized `references[..count]`.
        let initialized =
            unsafe { std::slice::from_raw_parts(references.as_ptr().cast::<u64>(), count) };
        self.roots
            .try_replace_encoded(initialized)
            .map_err(|err| match err {
                crate::heap::RootReplaceError::Capacity => ShadowRootError::Exhausted,
                crate::heap::RootReplaceError::Quota => ShadowRootError::Quota,
            })?;
        Ok(())
    }

    #[cfg(test)]
    unsafe fn prepare_roots(&mut self, frame: *const ShadowFrame) -> Result<(), String> {
        // SAFETY: Caller passes null or a valid `ShadowFrame` chain.
        match unsafe { self.prepare_roots_checked(frame) } {
            Ok(()) => Ok(()),
            Err(ShadowRootError::Exhausted) => {
                Err("shadow frame depth or root capacity exhausted".into())
            }
            Err(ShadowRootError::Quota) => Err("shadow root growth exceeds byte quota".into()),
            Err(ShadowRootError::Invalid) => Err("invalid shadow root count or slots".into()),
        }
    }

    #[cfg(test)]
    unsafe fn collect(&mut self, frame: *const ShadowFrame) -> Result<(), String> {
        // SAFETY: Caller passes null or a valid `ShadowFrame` chain.
        unsafe { self.prepare_roots(frame) }?;
        self.heap.collect(&self.roots)?;
        self.refresh_cached_handles();
        Ok(())
    }

    #[inline]
    pub(crate) fn clear_incoming(&mut self) {
        self.incoming_mask = 0;
    }

    fn list_node(&self, encoded: i64) -> Result<Option<(i64, i64)>, u32> {
        let reference = self
            .list_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if self
            .heap
            .has_layout(reference, self.heap.layout_for_index(0))
            .map_err(|_| STATUS_INVALID_ROOT)?
        {
            return Ok(None);
        }
        let RecordValue::Int(value) = self
            .heap
            .get(reference, 0)
            .map_err(|_| STATUS_INVALID_ROOT)?
        else {
            return Err(STATUS_INVALID_ROOT);
        };
        let RecordValue::Ref(tail) = self
            .heap
            .get(reference, 1)
            .map_err(|_| STATUS_INVALID_ROOT)?
        else {
            return Err(STATUS_INVALID_ROOT);
        };
        Ok(Some((value, tail.encoded() as i64)))
    }

    #[allow(clippy::type_complexity)]
    pub(super) fn list_int_slice_shared(
        &self,
        encoded: i64,
    ) -> Result<Option<(Arc<[u8]>, usize, usize)>, u32> {
        let reference = self
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        self.heap
            .int_slice_shared(reference)
            .map_err(|_| STATUS_INVALID_ROOT)
    }

    pub(super) fn list_int_slice_copy(
        &self,
        encoded: i64,
        out: &mut [i64],
    ) -> Result<Option<usize>, u32> {
        let reference = self
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let Some((bytes, start, len)) = self
            .heap
            .int_slice_view(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?
        else {
            return Ok(None);
        };
        if len > out.len() {
            return Err(wings_abi::STATUS_SEND_REJECTED);
        }
        crate::heap::decode_int_slice_all(bytes, start, len, out);
        Ok(Some(len))
    }
}
