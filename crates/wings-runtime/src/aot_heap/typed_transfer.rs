mod import;
#[cfg(test)]
pub(super) use import::import_typed_value;
pub(super) use import::import_typed_value_ctx;

use wings_abi::{
    MAX_LIST_DEPTH, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT, ScalarContext, SchemaSet, ValueType,
};

use crate::Reservation;
use crate::heap::RecordValue;
use crate::message_values::{SharedIntSlice, TypedBuffer, TypedValue, TypedValueStats};

use super::context::HeapContext;
use super::transfer;

/// Accumulated export statistics built in one pass while traversing a managed
/// collection/record graph, avoiding redundant `TypedValue::byte_size()` walks.
#[derive(Default)]
pub(super) struct ExportAcc {
    pub(super) stats: TypedValueStats,
    pub(super) budget_bytes: usize,
}

#[cfg(test)]
pub(crate) unsafe fn export_typed_list_root(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    unsafe { export_typed_list_root_charged(context, encoded, overflow_status, None) }
        .map(|(v, _, _)| v)
}

pub(crate) unsafe fn export_typed_list_root_charged(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
    expected: Option<(ValueType, SchemaSet<'_>)>,
) -> Result<(TypedValue, TypedValueStats, Option<Reservation>), u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context) }
        .map_err(|_| STATUS_INVALID_ROOT)?
        .with_stage(crate::LimitStage::Send);
    let mut prepaid = None;
    let (value, stats) =
        export_typed_list_root_ctx(&mut ctx, encoded, overflow_status, &mut prepaid, expected)?;
    Ok((value, stats, prepaid))
}

pub(super) fn export_typed_list_root_ctx(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
    expected: Option<(ValueType, SchemaSet<'_>)>,
) -> Result<(TypedValue, TypedValueStats), u32> {
    let mut acc = ExportAcc::default();
    let value = export_list_value(
        ctx,
        encoded,
        0,
        &mut acc,
        overflow_status,
        prepaid,
        expected,
    )?;
    debug_assert_eq!(acc.stats, TypedValueStats::compute(&value));
    Ok((value, acc.stats))
}

fn export_list_value(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    depth: usize,
    acc: &mut ExportAcc,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
    expected: Option<(ValueType, SchemaSet<'_>)>,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        ctx.record_limit(
            "export_list",
            crate::LimitKind::MessageDepth,
            depth as u64,
            MAX_LIST_DEPTH as u64,
            None,
        );
        return Err(overflow_status);
    }
    if depth > acc.stats.max_depth {
        acc.stats.max_depth = depth;
    }
    let budget = ctx.heap().transfer_budget();
    acc.stats.nodes = acc.stats.nodes.saturating_add(1);
    if acc.stats.nodes > budget.max_nodes {
        ctx.record_limit(
            "export_list",
            crate::LimitKind::MessageNodes,
            acc.stats.nodes as u64,
            budget.max_nodes as u64,
            None,
        );
        return Err(overflow_status);
    }
    let head_layout = {
        let heap = ctx.heap();
        let reference = heap
            .list_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if heap
            .heap
            .has_layout(reference, heap.heap.layout_for_index(0))
            .map_err(|_| STATUS_INVALID_ROOT)?
        {
            acc.stats.byte_size = acc
                .stats
                .byte_size
                .saturating_add(std::mem::size_of::<TypedValue>());
            return Ok(TypedValue::IntList(Vec::new()));
        }
        if heap
            .heap
            .has_layout(reference, heap.heap.layout_for_index(1))
            .map_err(|_| STATUS_INVALID_ROOT)?
            || heap
                .heap
                .int_slice_view(reference)
                .map_err(|_| STATUS_INVALID_ROOT)?
                .is_some()
        {
            1u16
        } else {
            2u16
        }
    };
    if head_layout == 1 {
        if let Some((data, slice_start, slice_len)) = ctx.heap().list_int_slice_shared(encoded)? {
            return super::shared_transfer::export_typed_shared_int_slice(
                ctx,
                data,
                slice_start,
                slice_len,
                depth,
                acc,
                overflow_status,
            );
        }
        let mut values = Vec::new();
        let mut current = encoded;
        loop {
            ctx.checkpoint(true)?;
            let heap = ctx.heap();
            let cur_ref = heap
                .heap
                .import_reference(current as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if let Some((bytes, start, len)) = heap
                .heap
                .int_slice_view(cur_ref)
                .map_err(|_| STATUS_INVALID_ROOT)?
            {
                acc.stats.nodes = acc.stats.nodes.saturating_add(len);
                acc.budget_bytes = acc.budget_bytes.saturating_add(len.saturating_mul(8));
                if acc.stats.nodes > budget.max_nodes {
                    ctx.record_limit(
                        "export_list",
                        crate::LimitKind::MessageNodes,
                        acc.stats.nodes as u64,
                        budget.max_nodes as u64,
                        None,
                    );
                    return Err(overflow_status);
                }
                if acc.budget_bytes > budget.max_bytes {
                    ctx.record_limit(
                        "export_list",
                        crate::LimitKind::MessageBytes,
                        acc.budget_bytes as u64,
                        budget.max_bytes as u64,
                        None,
                    );
                    return Err(overflow_status);
                }
                values.try_reserve(len).map_err(|_| STATUS_HEAP_EXHAUSTED)?;
                for i in 0..len {
                    values.push(crate::heap::decode_int_slice_at(bytes, start + i));
                }
                break;
            }
            let Some((value, tail)) = heap.list_node(current)? else {
                break;
            };
            acc.stats.nodes = acc.stats.nodes.saturating_add(1);
            acc.budget_bytes = acc.budget_bytes.saturating_add(8);
            if acc.stats.nodes > budget.max_nodes {
                ctx.record_limit(
                    "export_list",
                    crate::LimitKind::MessageNodes,
                    acc.stats.nodes as u64,
                    budget.max_nodes as u64,
                    None,
                );
                return Err(overflow_status);
            }
            if acc.budget_bytes > budget.max_bytes {
                ctx.record_limit(
                    "export_list",
                    crate::LimitKind::MessageBytes,
                    acc.budget_bytes as u64,
                    budget.max_bytes as u64,
                    None,
                );
                return Err(overflow_status);
            }
            values.try_reserve(1).map_err(|_| STATUS_HEAP_EXHAUSTED)?;
            values.push(value);
            current = tail;
        }
        #[cfg(feature = "transfer-probe")]
        if !values.is_empty() {
            crate::allocator::record_payload_copy(values.len() * std::mem::size_of::<i64>());
        }
        if values.len() >= crate::heap::SHARED_INT_LIST_THRESHOLD {
            let data = crate::heap::encode_int_slice(&values);
            let _ = ctx.heap_mut().heap.try_promote_cons_to_int_slice(
                encoded as u64,
                data.clone(),
                values.len(),
            );
            acc.stats.byte_size = acc
                .stats
                .byte_size
                .saturating_add(std::mem::size_of::<TypedValue>().saturating_add(data.len()));
            acc.stats.payload_bytes = acc
                .stats
                .payload_bytes
                .saturating_add(values.len().saturating_mul(8));
            return Ok(TypedValue::SharedIntList(SharedIntSlice {
                data,
                start: 0,
                len: values.len() as u32,
            }));
        }
        acc.stats.byte_size = acc.stats.byte_size.saturating_add(
            std::mem::size_of::<TypedValue>().saturating_add(values.len().saturating_mul(8)),
        );
        return Ok(TypedValue::IntList(values));
    }
    acc.stats.byte_size = acc
        .stats
        .byte_size
        .saturating_add(std::mem::size_of::<TypedValue>());
    let elem_expected = expected.and_then(|(ty, schemas)| match ty {
        ValueType::ListRef(idx) => schemas.list_element(idx).map(|elem_ty| (elem_ty, schemas)),
        _ => None,
    });
    let mut items = Vec::new();
    let mut current = encoded;
    loop {
        ctx.checkpoint(true)?;
        let (head_ref, tail) = {
            let heap = ctx.heap();
            let reference = heap
                .list_reference(current as u64)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            if heap
                .heap
                .has_layout(reference, heap.heap.layout_for_index(0))
                .map_err(|_| STATUS_INVALID_ROOT)?
            {
                break;
            }
            let RecordValue::Ref(head_ref) = heap
                .heap
                .get(reference, 0)
                .map_err(|_| STATUS_INVALID_ROOT)?
            else {
                return Err(STATUS_INVALID_ROOT);
            };
            let RecordValue::Ref(tail_ref) = heap
                .heap
                .get(reference, 1)
                .map_err(|_| STATUS_INVALID_ROOT)?
            else {
                return Err(STATUS_INVALID_ROOT);
            };
            (head_ref, tail_ref.encoded() as i64)
        };
        let exported = export_ref_value(
            ctx,
            head_ref.encoded() as i64,
            depth + 1,
            acc,
            overflow_status,
            prepaid,
            elem_expected,
        )?;
        items.try_reserve(1).map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        items.push(exported);
        current = tail;
    }
    Ok(TypedValue::List(items))
}

pub(super) fn export_ref_value(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    depth: usize,
    acc: &mut ExportAcc,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
    expected: Option<(ValueType, SchemaSet<'_>)>,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(overflow_status);
    }
    ctx.checkpoint(true)?;
    let budget = ctx.heap().transfer_budget();
    let (reference, buffer) = {
        let heap = ctx.heap();
        let reference = heap
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let buffer = heap
            .heap
            .string_view(reference)
            .map(|(data, chars)| (data.len(), Some(chars as u32)))
            .or_else(|_| heap.heap.bytes(reference).map(|data| (data.len(), None)));
        (reference, buffer)
    };
    if let Ok((len, chars)) = buffer {
        if depth > acc.stats.max_depth {
            acc.stats.max_depth = depth;
        }
        acc.stats.nodes = acc.stats.nodes.saturating_add(1);
        acc.budget_bytes = acc.budget_bytes.saturating_add(len);
        if acc.stats.nodes > budget.max_nodes {
            ctx.record_limit(
                "export_value",
                crate::LimitKind::MessageNodes,
                acc.stats.nodes as u64,
                budget.max_nodes as u64,
                None,
            );
            return Err(overflow_status);
        }
        if acc.budget_bytes > budget.max_bytes {
            ctx.record_limit(
                "export_value",
                crate::LimitKind::MessageBytes,
                acc.budget_bytes as u64,
                budget.max_bytes as u64,
                None,
            );
            return Err(overflow_status);
        }
        acc.stats.byte_size = acc
            .stats
            .byte_size
            .saturating_add(std::mem::size_of::<TypedValue>().saturating_add(len));
        acc.stats.payload_bytes = acc.stats.payload_bytes.saturating_add(len);
        let is_string = chars.is_some();
        if len >= crate::heap::SHARED_BYTES_THRESHOLD
            && let Some(shared) = super::shared_transfer::share_bytes_for_transfer_ctx(
                ctx, reference, is_string, true,
            )?
        {
            return Ok(TypedValue::Buffer(TypedBuffer::Shared(shared, chars)));
        }
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(len)
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        let mut offset = 0usize;
        while offset < len {
            let batch_chunks = ctx.checkpoint_byte_batch(len - offset)?;
            let end = offset
                .saturating_add(batch_chunks.saturating_mul(256))
                .min(len);
            let (data, _) = transfer::message_buffer_meta(ctx.heap(), reference, is_string)?;
            owned.extend_from_slice(&data[offset..end]);
            offset = end;
        }
        return Ok(TypedValue::Buffer(if is_string {
            TypedBuffer::String(
                String::from_utf8(owned).map_err(|_| wings_abi::STATUS_INVALID_STRING)?,
            )
        } else {
            TypedBuffer::Bytes(owned)
        }));
    }
    if ctx.heap().heap.is_map(reference) {
        return super::typed_map::export_map_value(
            ctx,
            encoded,
            depth,
            acc,
            overflow_status,
            prepaid,
            expected,
        );
    }
    if ctx.heap().list_reference(encoded as u64).is_ok() {
        return export_list_value(ctx, encoded, depth, acc, overflow_status, prepaid, expected);
    }
    let named = {
        let heap = ctx.heap();
        let named_idx = heap
            .named_layouts()
            .iter()
            .position(|layout| {
                heap.heap
                    .has_layout(reference, heap.heap.layout_for_index(layout.layout_index))
                    .unwrap_or(false)
            })
            .ok_or(STATUS_INVALID_ROOT)?;
        heap.named_layouts()[named_idx]
    };
    if depth > acc.stats.max_depth {
        acc.stats.max_depth = depth;
    }
    acc.stats.nodes = acc.stats.nodes.saturating_add(1);
    if acc.stats.nodes > budget.max_nodes {
        return Err(overflow_status);
    }
    acc.stats.byte_size = acc
        .stats
        .byte_size
        .saturating_add(std::mem::size_of::<TypedValue>());
    let mut fields = Vec::new();
    fields
        .try_reserve_exact(named.count)
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
    let expected_record = expected.and_then(|(ty, schemas)| match ty {
        ValueType::RecordRef(idx) => schemas
            .records
            .get(usize::from(idx))
            .map(|rec| (rec, schemas)),
        _ => None,
    });
    for (field_idx, &field_ty) in named.types.iter().enumerate().take(named.count) {
        ctx.checkpoint(true)?;
        let raw = ctx
            .heap()
            .heap
            .get(reference, field_idx)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let field_expected = expected_record
            .and_then(|(rec, schemas)| rec.fields.get(field_idx).map(|(_, ty)| (*ty, schemas)));
        let val = match (field_ty, raw) {
            (ValueType::Int | ValueType::Float, RecordValue::Int(v)) => {
                record_scalar_field_stats(acc, depth + 1, budget.max_nodes, overflow_status)?;
                TypedValue::Int(v)
            }
            (ValueType::Bool, RecordValue::Bool(v)) => {
                record_scalar_field_stats(acc, depth + 1, budget.max_nodes, overflow_status)?;
                TypedValue::Bool(v)
            }
            (ValueType::Unit, RecordValue::Unit) => {
                record_scalar_field_stats(acc, depth + 1, budget.max_nodes, overflow_status)?;
                TypedValue::Unit
            }
            (ValueType::Pid, RecordValue::Int(v)) if v >= 0 => {
                record_scalar_field_stats(acc, depth + 1, budget.max_nodes, overflow_status)?;
                TypedValue::Pid(v)
            }
            (ty, RecordValue::Ref(r)) if ty.is_reference() => export_ref_value(
                ctx,
                r.encoded() as i64,
                depth + 1,
                acc,
                overflow_status,
                prepaid,
                field_expected,
            )?,
            _ => return Err(STATUS_INVALID_ROOT),
        };
        fields.push(val);
    }
    Ok(TypedValue::Record(fields))
}

#[inline]
fn record_scalar_field_stats(
    acc: &mut ExportAcc,
    child_depth: usize,
    max_nodes: usize,
    overflow_status: u32,
) -> Result<(), u32> {
    if child_depth > acc.stats.max_depth {
        acc.stats.max_depth = child_depth;
    }
    acc.stats.nodes = acc.stats.nodes.saturating_add(1);
    if acc.stats.nodes > max_nodes {
        return Err(overflow_status);
    }
    acc.stats.byte_size = acc
        .stats
        .byte_size
        .saturating_add(std::mem::size_of::<TypedValue>());
    Ok(())
}
