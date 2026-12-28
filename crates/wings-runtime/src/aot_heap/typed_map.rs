use wings_abi::{
    MAX_LIST_DEPTH, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT, ScalarContext, ShadowFrame,
    ValueType,
};

use crate::message_values::{MAX_TYPED_LIST_NODES, TypedValue};

use super::AotHeap;
use super::context::HeapContext;
use super::typed_transfer::{RootGuard, export_ref_value, import_typed_value};

pub(crate) unsafe fn export_typed_map_root(
    context: &mut ScalarContext,
    encoded: i64,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    let mut nodes = 0usize;
    let mut total_bytes = 0usize;
    unsafe {
        export_map_value(
            context,
            encoded,
            0,
            &mut nodes,
            &mut total_bytes,
            overflow_status,
        )
    }
}

pub(super) unsafe fn export_map_value(
    context: &mut ScalarContext,
    encoded: i64,
    depth: usize,
    nodes: &mut usize,
    total_bytes: &mut usize,
    overflow_status: u32,
) -> Result<TypedValue, u32> {
    if depth > MAX_LIST_DEPTH {
        return Err(overflow_status);
    }
    *nodes = nodes.saturating_add(1);
    if *nodes > MAX_TYPED_LIST_NODES {
        return Err(overflow_status);
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    let (snapshot, len, key_is_str, val_is_ref) = {
        let heap = unsafe { pointer.as_ref() }.ok_or(STATUS_INVALID_ROOT)?;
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
    let mut entries = Vec::new();
    entries
        .try_reserve_exact(len)
        .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
    if !key_is_str && !val_is_ref {
        // Pure-scalar map: check node budget upfront and drain via a single
        // O(N) DFS traversal instead of restarting from the root every 16 items.
        let added_nodes = len.saturating_mul(2);
        if nodes.saturating_add(added_nodes) > MAX_TYPED_LIST_NODES {
            return Err(overflow_status);
        }
        let mut raw_pairs = Vec::new();
        raw_pairs
            .try_reserve_exact(len)
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        snapshot.visit_all(&mut |entry| raw_pairs.push((entry.key, entry.value)));
        for chunk in raw_pairs.chunks(16) {
            crate::execution::runtime_checkpoint(context, true)?;
            for &(k_raw, v_raw) in chunk {
                entries.push((TypedValue::Int(k_raw as i64), TypedValue::Int(v_raw as i64)));
            }
        }
        *nodes = nodes.saturating_add(added_nodes);
        return Ok(TypedValue::Map(entries));
    }
    let mut cursor = 0usize;
    let mut window = [(0u64, 0u64); 16];
    while cursor < len {
        let count = snapshot.read_window(cursor, &mut window);
        if count == 0 {
            break;
        }
        for &(k_raw, v_raw) in &window[..count] {
            crate::execution::runtime_checkpoint(context, true)?;
            let k_val = if key_is_str {
                unsafe {
                    export_ref_value(
                        context,
                        k_raw as i64,
                        depth + 1,
                        nodes,
                        total_bytes,
                        overflow_status,
                    )
                }?
            } else {
                *nodes = nodes.saturating_add(1);
                if *nodes > MAX_TYPED_LIST_NODES {
                    return Err(overflow_status);
                }
                TypedValue::Int(k_raw as i64)
            };
            let v_val = if val_is_ref {
                unsafe {
                    export_ref_value(
                        context,
                        v_raw as i64,
                        depth + 1,
                        nodes,
                        total_bytes,
                        overflow_status,
                    )
                }?
            } else {
                *nodes = nodes.saturating_add(1);
                if *nodes > MAX_TYPED_LIST_NODES {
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

pub(super) unsafe fn import_map_value(
    context: &mut ScalarContext,
    idx: u16,
    entries: &[(TypedValue, TypedValue)],
    depth: usize,
) -> Result<i64, u32> {
    let map_schema = unsafe { &*context.heap_data.cast::<AotHeap>() }
        .map_schemas()
        .get(usize::from(idx))
        .copied()
        .ok_or(STATUS_INVALID_ROOT)?;

    let flags = u8::from(map_schema.key == ValueType::StringRef)
        | (u8::from(map_schema.value.is_reference()) << 1);
    let key_is_ref = map_schema.key.is_reference();
    let val_is_ref = map_schema.value.is_reference();

    // Pure-scalar map bulk-build fast path: deduplicate keys, hash once, build
    // the entire HAMT in one pass (`PreparedMap::from_bulk_entries`), and
    // commit a single heap slot instead of N intermediate root versions.
    if !key_is_ref && !val_is_ref {
        if entries.is_empty() {
            // SAFETY: Caller upholds valid `ScalarContext` with initialized `heap_data`.
            let mut ctx = unsafe { HeapContext::new(context)? };
            return super::map_ops::map_empty(&mut ctx, u64::from(flags)).map(|r| r as i64);
        }
        let mut bulk: Vec<crate::heap::map::MapEntry> = Vec::new();
        bulk.try_reserve_exact(entries.len())
            .map_err(|_| STATUS_HEAP_EXHAUSTED)?;
        let mut seen: std::collections::HashMap<u64, usize> =
            std::collections::HashMap::with_capacity(entries.len());
        for (k_val, v_val) in entries {
            crate::execution::runtime_checkpoint(context, true)?;
            let k_raw =
                unsafe { import_typed_value(context, k_val, map_schema.key, depth + 1) }? as u64;
            let v_raw =
                unsafe { import_typed_value(context, v_val, map_schema.value, depth + 1) }? as u64;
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
        let pointer = context.heap_data.cast::<AotHeap>();
        let mut gc = super::collect::GcEscalation::None;
        let prepared = loop {
            let account = unsafe { &*pointer }.account().clone();
            match crate::heap::PreparedMap::from_bulk_entries(flags, &bulk, &account) {
                Ok(p) => break p,
                Err(STATUS_HEAP_EXHAUSTED) => {
                    if !unsafe { super::collect::collect_for_retry(context, &mut gc) }? {
                        return Err(STATUS_HEAP_EXHAUSTED);
                    }
                }
                Err(status) => return Err(status),
            }
        };
        // SAFETY: Caller upholds valid `ScalarContext` with initialized `heap_data`.
        let mut ctx = unsafe { HeapContext::new(context)? };
        return super::map_ops::commit_prepared_map(&mut ctx, prepared).map(|r| r as i64);
    }

    // SAFETY: Caller upholds valid `ScalarContext` with initialized `heap_data`.
    let mut acc = {
        let mut ctx = unsafe { HeapContext::new(context)? };
        super::map_ops::map_empty(&mut ctx, u64::from(flags))?
    };
    let mut root_slots = [acc, 0u64, 0u64];
    let prev_roots = context.roots;
    let mut frame = ShadowFrame {
        previous: prev_roots,
        slots: root_slots.as_ptr(),
        count: 1,
    };
    let frame_ptr = std::ptr::addr_of_mut!(frame);
    context.roots = frame_ptr;
    let _guard = RootGuard {
        context: std::ptr::from_mut(context),
        prev: prev_roots,
    };
    for (k_val, v_val) in entries {
        crate::execution::runtime_checkpoint(context, true)?;
        let k_raw = unsafe { import_typed_value(context, k_val, map_schema.key, depth + 1) }?;
        let mut rc = 1usize;
        if key_is_ref {
            root_slots[rc] = k_raw as u64;
            rc += 1;
            unsafe { (*frame_ptr).count = rc };
        }
        let v_raw = unsafe { import_typed_value(context, v_val, map_schema.value, depth + 1) }?;
        if val_is_ref {
            root_slots[rc] = v_raw as u64;
            rc += 1;
            unsafe { (*frame_ptr).count = rc };
        }
        acc = {
            // SAFETY: `frame` is linked on `context.roots` and `heap_data` is valid.
            let mut ctx = unsafe { HeapContext::new(context)? };
            super::map_ops::map_call(
                &mut ctx,
                wings_abi::HEAP_MAP_SET,
                [acc as i64, k_raw, v_raw],
                false,
            )?
        };
        root_slots[0] = acc;
        unsafe { (*frame_ptr).count = 1 };
    }
    Ok(acc as i64)
}
