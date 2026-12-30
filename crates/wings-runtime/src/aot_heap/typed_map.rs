use wings_abi::{
    MAX_LIST_DEPTH, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT, ScalarContext, ValueType,
};

use crate::Reservation;
use crate::message_values::TypedValue;

use super::context::HeapContext;
use super::typed_transfer::{export_ref_value, import_typed_value_ctx};

pub(super) fn reserve_export_bytes(
    ctx: &mut HeapContext<'_>,
    bytes: usize,
    prepaid: &mut Option<Reservation>,
) -> Result<(), u32> {
    if bytes == 0 {
        return Ok(());
    }
    let account = ctx.heap().account().clone();
    let charge = match account.reserve_bytes(bytes as u64) {
        Ok(charge) => charge,
        Err(_) => {
            ctx.heap_mut().heap.drop_spare_buffer();
            account
                .reserve_bytes(bytes as u64)
                .map_err(|_| STATUS_HEAP_EXHAUSTED)?
        }
    };
    match prepaid {
        Some(existing) => existing.merge(charge),
        None => *prepaid = Some(charge),
    }
    Ok(())
}

fn reserve_import_scratch(
    ctx: &mut HeapContext<'_>,
    bytes: usize,
) -> Result<Option<Reservation>, u32> {
    if bytes == 0 {
        return Ok(None);
    }
    let mut gc = super::collect::GcEscalation::None;
    loop {
        let account = ctx.heap().account().clone();
        match account.reserve_bytes(bytes as u64) {
            Ok(charge) => return Ok(Some(charge)),
            Err(_) => {
                if !ctx.collect_for_retry(&mut gc)? {
                    return Err(STATUS_HEAP_EXHAUSTED);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) unsafe fn export_typed_map_root(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    unsafe { export_typed_map_root_charged(context, encoded, overflow_status) }.map(|(v, _)| v)
}

pub(crate) unsafe fn export_typed_map_root_charged(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
) -> Result<(TypedValue, Option<Reservation>), u32> {
    // SAFETY: Caller passes a valid `ScalarContext` whose `heap_data` points to `AotHeap`.
    let mut ctx = unsafe { HeapContext::new(context) }.map_err(|_| STATUS_INVALID_ROOT)?;
    let mut prepaid = None;
    let value = export_typed_map_root_ctx(&mut ctx, encoded, overflow_status, &mut prepaid)?;
    Ok((value, prepaid))
}

pub(super) fn export_typed_map_root_ctx(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
) -> Result<TypedValue, u32> {
    let mut nodes = 0usize;
    let mut total_bytes = 0usize;
    export_map_value(
        ctx,
        encoded,
        0,
        &mut nodes,
        &mut total_bytes,
        overflow_status,
        prepaid,
    )
}

pub(super) fn export_map_value(
    ctx: &mut HeapContext<'_>,
    encoded: i64,
    depth: usize,
    nodes: &mut usize,
    total_bytes: &mut usize,
    overflow_status: u32,
    prepaid: &mut Option<Reservation>,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(overflow_status);
    }
    let max_nodes = ctx.heap().transfer_budget().max_nodes;
    *nodes = nodes.saturating_add(1);
    if *nodes > max_nodes {
        return Err(overflow_status);
    }
    let (snapshot, len, key_is_str, val_is_ref) = {
        let heap = ctx.heap();
        let reference = heap
            .heap
            .import_reference(encoded as u64)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let stored = heap.heap.map(reference).map_err(|_| STATUS_INVALID_ROOT)?;
        (
            stored.snapshot(),
            stored.len(),
            stored.key_is_str(),
            stored.val_is_ref(),
        )
    };
    if !key_is_str && !val_is_ref {
        // Pure-scalar map: check node budget upfront before charging or allocating,
        // then stream entries in a single O(N) traversal with chunked checkpoints.
        let added_nodes = len.saturating_mul(2);
        if nodes.saturating_add(added_nodes) > max_nodes {
            return Err(overflow_status);
        }
        reserve_export_bytes(
            ctx,
            len.saturating_mul(std::mem::size_of::<(TypedValue, TypedValue)>()),
            prepaid,
        )?;
        let mut entries = Vec::new();
        entries
            .try_reserve_exact(len)
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        let mut step = 0usize;
        snapshot.try_visit_all(&mut |entry| {
            if step.is_multiple_of(16) {
                ctx.checkpoint(true)?;
            }
            step += 1;
            entries.push((
                TypedValue::Int(entry.key as i64),
                TypedValue::Int(entry.value as i64),
            ));
            Ok(())
        })?;
        *nodes = nodes.saturating_add(added_nodes);
        return Ok(TypedValue::Map(entries));
    }
    if nodes.saturating_add(len.saturating_mul(2)) > max_nodes {
        return Err(overflow_status);
    }
    reserve_export_bytes(
        ctx,
        len.saturating_mul(std::mem::size_of::<(TypedValue, TypedValue)>()),
        prepaid,
    )?;
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(len)
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
    let mut cursor = 0usize;
    let mut window = [(0u64, 0u64); 16];
    while cursor < len {
        let count = snapshot.read_window(cursor, &mut window);
        if count == 0 {
            break;
        }
        for &(k_raw, v_raw) in &window[..count] {
            ctx.checkpoint(true)?;
            let k_val = if key_is_str {
                export_ref_value(
                    ctx,
                    k_raw as i64,
                    depth + 1,
                    nodes,
                    total_bytes,
                    overflow_status,
                    prepaid,
                )?
            } else {
                *nodes = nodes.saturating_add(1);
                if *nodes > max_nodes {
                    return Err(overflow_status);
                }
                TypedValue::Int(k_raw as i64)
            };
            let v_val = if val_is_ref {
                export_ref_value(
                    ctx,
                    v_raw as i64,
                    depth + 1,
                    nodes,
                    total_bytes,
                    overflow_status,
                    prepaid,
                )?
            } else {
                *nodes = nodes.saturating_add(1);
                if *nodes > max_nodes {
                    return Err(overflow_status);
                }
                TypedValue::Int(v_raw as i64)
            };
            entries.push((k_val, v_val));
        }
        cursor += count;
    }
    Ok(TypedValue::Map(entries))
}

pub(super) fn import_map_value(
    ctx: &mut HeapContext<'_>,
    idx: u16,
    entries: &[(TypedValue, TypedValue)],
    depth: usize,
) -> Result<i64, u32> {
    let map_schema = ctx
        .heap()
        .map_schemas()
        .get(usize::from(idx))
        .copied()
        .ok_or(STATUS_INVALID_ROOT)?;

    let flags = u8::from(map_schema.key == ValueType::StringRef)
        | (u8::from(map_schema.value.is_reference()) << 1);
    let key_is_ref = map_schema.key.is_reference();
    let val_is_ref = map_schema.value.is_reference();

    // Pure-scalar map bulk-build fast path: admit temporary `bulk` and `seen`
    // buffers through Process -> Tenant -> Runtime before allocation, drop
    // `seen` before HAMT construction to minimize peak quota, and commit one
    // heap slot instead of N intermediate root versions.
    if !key_is_ref && !val_is_ref {
        if entries.is_empty() {
            return super::map_ops::map_empty(ctx, u64::from(flags)).map(|r| r as i64);
        }
        let bulk_bytes = entries
            .len()
            .saturating_mul(std::mem::size_of::<crate::heap::map::MapEntry>());
        let bulk_charge = reserve_import_scratch(ctx, bulk_bytes)?;
        let mut bulk: Vec<crate::heap::map::MapEntry> = Vec::new();
        bulk.try_reserve_exact(entries.len())
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        let seen_buckets = entries
            .len()
            .saturating_mul(8)
            .div_ceil(7)
            .max(8)
            .next_power_of_two();
        let seen_bytes = seen_buckets.saturating_mul(std::mem::size_of::<(u64, usize)>() + 1);
        let seen_charge = reserve_import_scratch(ctx, seen_bytes)?;
        let mut seen: std::collections::HashMap<u64, usize> = std::collections::HashMap::new();
        seen.try_reserve(entries.len())
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        for (k_val, v_val) in entries {
            ctx.checkpoint(true)?;
            let k_raw = import_typed_value_ctx(ctx, k_val, map_schema.key, depth + 1)? as u64;
            let v_raw = import_typed_value_ctx(ctx, v_val, map_schema.value, depth + 1)? as u64;
            let entry = crate::heap::map::MapEntry {
                hash: crate::heap::map::hash_scalar_key(k_raw),
                key: k_raw,
                value: v_raw,
            };
            if let Some(&pos) = seen.get(&k_raw) {
                bulk[pos] = entry;
            } else {
                seen.insert(k_raw, bulk.len());
                bulk.push(entry);
            }
        }
        drop(seen);
        drop(seen_charge);
        let mut gc = super::collect::GcEscalation::None;
        let prepared = loop {
            let account = ctx.heap().account().clone();
            match crate::heap::PreparedMap::from_bulk_entries(
                flags,
                &mut bulk,
                &account,
                &mut || ctx.checkpoint(true),
            ) {
                Ok(p) => break p,
                Err(STATUS_HEAP_EXHAUSTED) => {
                    if !ctx.collect_for_retry(&mut gc)? {
                        return Err(STATUS_HEAP_EXHAUSTED);
                    }
                }
                Err(status) => return Err(status),
            }
        };
        drop(bulk);
        drop(bulk_charge);
        return super::map_ops::commit_prepared_map(ctx, prepared).map(|r| r as i64);
    }

    let mut acc = super::map_ops::map_empty(ctx, u64::from(flags))?;
    ctx.with_dynamic_roots([acc, 0u64, 0u64], 1, |ctx, roots| {
        for (k_val, v_val) in entries {
            ctx.checkpoint(true)?;
            let k_raw = import_typed_value_ctx(ctx, k_val, map_schema.key, depth + 1)?;
            let mut rc = 1usize;
            if key_is_ref {
                roots.set(rc, k_raw as u64);
                rc += 1;
                roots.set_count(rc);
            }
            let v_raw = import_typed_value_ctx(ctx, v_val, map_schema.value, depth + 1)?;
            if val_is_ref {
                roots.set(rc, v_raw as u64);
                rc += 1;
                roots.set_count(rc);
            }
            acc = super::map_ops::map_call(
                ctx,
                wings_abi::HeapOp::MapSet,
                [acc as i64, k_raw, v_raw],
                false,
            )?;
            roots.set(0, acc);
            roots.set_count(1);
        }
        Ok(acc as i64)
    })
}
