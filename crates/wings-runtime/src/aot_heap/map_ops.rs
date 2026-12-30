//! Persistent HAMT `map<K, V>` heap operations with budgeted string-key
//! hashing/comparison and optional unique-slot in-place mutation.

use wings_abi::{HeapOp, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT};

#[cfg(feature = "transfer-probe")]
use crate::heap::InplaceOutcome;
use crate::heap::map::{
    FNV_OFFSET, MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry, fnv1a_finish, fnv1a_update,
    hash_scalar_key,
};
use crate::heap::{PreparedMap, StoredMap};

use super::AotHeap;
use super::collect::GcEscalation;
use super::context::HeapContext;

const MAP_FLAGS_MASK: u8 = MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF;
const STR_CHUNK: usize = 256;

pub(super) struct MapWindow {
    map: u64,
    start: usize,
    count: usize,
    pairs: [(u64, u64); 16],
    _charge: crate::Reservation,
}

impl AotHeap {
    pub(crate) fn committed_map_entries(
        &self,
        state: wings_abi::ValueType,
    ) -> Vec<(usize, Vec<(i64, i64)>)> {
        let Some(reference) = self.committed_ref() else {
            return Vec::new();
        };
        match state {
            wings_abi::ValueType::MapRef(_) => self
                .stored_map_entries(reference)
                .map(|entries| vec![(0, entries)])
                .unwrap_or_default(),
            wings_abi::ValueType::RecordRef(_) => {
                let mut maps = Vec::new();
                let mut field = 0;
                while let Ok(value) = self.heap.get(reference, field) {
                    if let crate::heap::RecordValue::Ref(reference) = value
                        && let Some(entries) = self.stored_map_entries(reference)
                    {
                        maps.push((field, entries));
                    }
                    field += 1;
                }
                maps
            }
            _ => Vec::new(),
        }
    }

    fn stored_map_entries(&self, reference: crate::HeapRef) -> Option<Vec<(i64, i64)>> {
        let map = self.heap.map(reference).ok()?;
        let mut entries = Vec::with_capacity(map.len());
        map.visit_all(&mut |entry| {
            entries.push((entry.key as i64, entry.value as i64));
        });
        Some(entries)
    }

    fn map_pair(&mut self, encoded: u64, index: usize) -> Result<(u64, u64), u32> {
        let reference = self
            .heap
            .import_reference(encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let stored = self.heap.map(reference).map_err(|_| STATUS_INVALID_ROOT)?;
        if index >= stored.len() {
            return Err(STATUS_INVALID_ROOT);
        }
        let single = || {
            stored
                .entry_at(index)
                .map(|entry| (entry.key, entry.value))
                .ok_or(STATUS_INVALID_ROOT)
        };
        if stored.len() <= 8 {
            return single();
        }
        let mut window = match self.cold.as_mut().and_then(|cold| cold.map_iter.take()) {
            Some(window) => window,
            None => {
                let Ok(charge) = self.account().reserve_bytes(size_of::<MapWindow>() as u64) else {
                    return single();
                };
                Box::new(MapWindow {
                    map: 0,
                    start: 0,
                    count: 0,
                    pairs: [(0, 0); 16],
                    _charge: charge,
                })
            }
        };
        if window.map != encoded || index.wrapping_sub(window.start) >= window.count {
            window.map = encoded;
            window.start = index;
            window.count = stored.read_window(index, &mut window.pairs);
        }
        let pair = window.pairs[index - window.start];
        if let Ok(cold) = self.try_ensure_cold() {
            cold.map_iter = Some(window);
        }
        Ok(pair)
    }

    fn lookup_result(
        &mut self,
        operation: HeapOp,
        map: u64,
        key: u64,
        found: Option<u64>,
    ) -> Result<u64, u32> {
        if operation == HeapOp::MapContains {
            if let Some(value) = found
                && let Ok(cold) = self.try_ensure_cold()
            {
                cold.lookup = Some((map, key, value));
            }
            Ok(u64::from(found.is_some()))
        } else {
            found.ok_or(STATUS_INVALID_ROOT)
        }
    }
}

fn hash_key(ctx: &mut HeapContext<'_>, key: u64, key_is_str: bool) -> Result<u64, u32> {
    if !key_is_str {
        return Ok(hash_scalar_key(key));
    }
    let mut offset = 0usize;
    let mut state = FNV_OFFSET;
    loop {
        ctx.checkpoint(true)?;
        let heap = ctx.heap();
        let reference = heap
            .heap
            .import_reference(key)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let bytes = heap
            .heap
            .string_bytes(reference)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if offset >= bytes.len() {
            return Ok(fnv1a_finish(state));
        }
        let end = (offset + STR_CHUNK).min(bytes.len());
        state = fnv1a_update(state, &bytes[offset..end]);
        offset = end;
        if offset == bytes.len() {
            return Ok(fnv1a_finish(state));
        }
    }
}

fn keys_equal(
    ctx: &mut HeapContext<'_>,
    left: u64,
    right: u64,
    key_is_str: bool,
) -> Result<bool, u32> {
    if left == right {
        return Ok(true);
    }
    if !key_is_str {
        return Ok(false);
    }
    let mut offset = 0usize;
    loop {
        ctx.checkpoint(true)?;
        let heap = ctx.heap();
        let left_ref = heap
            .heap
            .import_reference(left)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let right_ref = heap
            .heap
            .import_reference(right)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let left_bytes = heap
            .heap
            .string_bytes(left_ref)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let right_bytes = heap
            .heap
            .string_bytes(right_ref)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        if left_bytes.len() != right_bytes.len() {
            return Ok(false);
        }
        if offset >= left_bytes.len() {
            return Ok(true);
        }
        let end = (offset + STR_CHUNK).min(left_bytes.len());
        if left_bytes[offset..end] != right_bytes[offset..end] {
            return Ok(false);
        }
        offset = end;
        if offset == left_bytes.len() {
            return Ok(true);
        }
    }
}

pub(super) fn commit_prepared_map(
    ctx: &mut HeapContext<'_>,
    prepared: PreparedMap,
) -> Result<u64, u32> {
    let mut prepared = Some(prepared);
    let mut gc = GcEscalation::None;
    loop {
        let mut cursor = 0;
        loop {
            ctx.checkpoint(true)?;
            match ctx
                .heap_mut()
                .heap
                .allocate_map_chunk(&mut prepared, &mut cursor)
            {
                Ok(Some(reference)) => return Ok(reference.encoded()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if !ctx.collect_for_retry(&mut gc)? {
            ctx.record_slot_or_byte_exhausted("commit_map", 0);
            return Err(STATUS_HEAP_EXHAUSTED);
        }
    }
}

pub(super) fn map_empty(ctx: &mut HeapContext<'_>, flags: u64) -> Result<u64, u32> {
    let flags = u8::try_from(flags).map_err(|_| STATUS_INVALID_ROOT)?;
    if (flags & !MAP_FLAGS_MASK) != 0 {
        return Err(STATUS_INVALID_ROOT);
    }
    commit_prepared_map(ctx, PreparedMap::empty(flags))
}

pub(super) fn map_len(ctx: &HeapContext<'_>, encoded: u64) -> Result<u64, u32> {
    let heap = ctx.heap();
    let reference = heap
        .heap
        .import_reference(encoded)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let map = heap.heap.map(reference).map_err(|_| STATUS_INVALID_ROOT)?;
    Ok(map.len() as u64)
}

pub(super) fn map_call(
    ctx: &mut HeapContext<'_>,
    operation: HeapOp,
    arguments: [i64; 3],
    inplace: bool,
) -> Result<u64, u32> {
    let map_encoded = arguments[0] as u64;
    #[cfg(feature = "transfer-probe")]
    if operation == HeapOp::MapSet {
        crate::heap::map_probe::record_map_set();
        if !inplace {
            crate::heap::map_probe::record_inplace_not_requested();
        }
    }
    let mut precomputed_hash: Option<u64> = None;
    if inplace && operation == HeapOp::MapSet {
        let key = arguments[1] as u64;
        let value = arguments[2] as u64;
        let (committed_hit, key_is_str, str_key_ok) = {
            let heap = ctx.heap_mut();
            let reference = match heap.heap.import_reference(map_encoded) {
                Ok(reference) => reference,
                Err(_) => {
                    #[cfg(feature = "transfer-probe")]
                    crate::heap::map_probe::record_inplace_outcome(InplaceOutcome::Unsupported);
                    return Err(STATUS_INVALID_ROOT);
                }
            };
            let stored = match heap.heap.map(reference) {
                Ok(stored) => stored,
                Err(_) => {
                    #[cfg(feature = "transfer-probe")]
                    crate::heap::map_probe::record_inplace_outcome(InplaceOutcome::Unsupported);
                    return Err(STATUS_INVALID_ROOT);
                }
            };
            let key_is_str = stored.key_is_str();
            let val_is_ref = stored.val_is_ref();
            let committed_hit = heap.committed == map_encoded;
            let mut str_key_ok = true;
            if !committed_hit && key_is_str {
                let key_ref = heap
                    .heap
                    .import_reference(key)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                let key_bytes = heap
                    .heap
                    .string_bytes(key_ref)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                str_key_ok = key_bytes.len() <= STR_CHUNK;
                heap.heap.pin_shared(key_ref);
            }
            if !committed_hit && val_is_ref {
                let val_ref = heap
                    .heap
                    .import_reference(value)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                heap.heap.pin_shared(val_ref);
            }
            (committed_hit, key_is_str, str_key_ok)
        };
        if committed_hit {
            #[cfg(feature = "transfer-probe")]
            crate::heap::map_probe::record_inplace_committed();
        } else if !str_key_ok {
            #[cfg(feature = "transfer-probe")]
            crate::heap::map_probe::record_inplace_outcome(InplaceOutcome::Unsupported);
        } else {
            let hash = if key_is_str {
                let h = hash_key(ctx, key, true)?;
                precomputed_hash = Some(h);
                h
            } else {
                hash_scalar_key(key)
            };
            let heap = ctx.heap_mut();
            let reference = heap
                .heap
                .import_reference(map_encoded)
                .map_err(|_| STATUS_INVALID_ROOT)?;
            let entry = MapEntry { hash, key, value };
            let outcome = heap.heap.replace_unique_outcome(reference, entry);
            #[cfg(feature = "transfer-probe")]
            let replaced = crate::heap::map_probe::record_inplace_outcome(outcome);
            #[cfg(not(feature = "transfer-probe"))]
            let replaced = outcome.is_success();
            if replaced {
                if let Some(cold) = &mut heap.cold {
                    cold.lookup = None;
                    cold.map_iter = None;
                }
                return Ok(map_encoded);
            }
        }
    }
    if matches!(operation, HeapOp::MapKeyAt | HeapOp::MapValAt) {
        ctx.checkpoint(true)?;
        let index = usize::try_from(arguments[1]).map_err(|_| STATUS_INVALID_ROOT)?;
        let (key, value) = ctx.heap_mut().map_pair(map_encoded, index)?;
        return Ok(if operation == HeapOp::MapKeyAt {
            key
        } else {
            value
        });
    }
    let snapshot = {
        let heap = ctx.heap();
        let reference = heap
            .heap
            .import_reference(map_encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let stored = heap.heap.map(reference).map_err(|_| STATUS_INVALID_ROOT)?;
        if operation == HeapOp::MapGet
            && let Some((map, key, value)) = heap.cold.as_ref().and_then(|cold| cold.lookup)
            && map == map_encoded
            && key == arguments[1] as u64
        {
            return Ok(value);
        }
        if matches!(operation, HeapOp::MapContains | HeapOp::MapGet) && !stored.key_is_str() {
            let key = arguments[1] as u64;
            let found = stored.lookup(hash_scalar_key(key), key, &mut |left, right| {
                Ok(left == right)
            })?;
            return ctx
                .heap_mut()
                .lookup_result(operation, map_encoded, key, found);
        }
        stored.snapshot()
    };
    match operation {
        HeapOp::MapContains | HeapOp::MapGet => {
            let key = arguments[1] as u64;
            let key_is_str = snapshot.key_is_str();
            let hash = hash_key(ctx, key, key_is_str)?;
            let mut eq = |left: u64, right: u64| keys_equal(ctx, left, right, key_is_str);
            let found = snapshot.lookup(hash, key, &mut eq)?;
            let heap = ctx.heap_mut();
            if operation == HeapOp::MapContains && found.is_some() {
                let reference = heap
                    .heap
                    .import_reference(key)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                heap.heap.pin_shared(reference);
            }
            heap.lookup_result(operation, map_encoded, key, found)
        }
        HeapOp::MapSet => {
            let key = arguments[1] as u64;
            let value = arguments[2] as u64;
            let key_is_str = snapshot.key_is_str();
            let val_is_ref = snapshot.val_is_ref();
            if key_is_str {
                let heap = ctx.heap_mut();
                let key_ref = heap
                    .heap
                    .import_reference(key)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                heap.heap
                    .string_bytes(key_ref)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                heap.heap.pin_shared(key_ref);
            }
            if val_is_ref {
                let heap = ctx.heap_mut();
                let val_ref = heap
                    .heap
                    .import_reference(value)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                heap.heap.pin_shared(val_ref);
            }
            let hash = match precomputed_hash {
                Some(h) => h,
                None => hash_key(ctx, key, key_is_str)?,
            };
            let entry = MapEntry { hash, key, value };
            let prepared = prepare_map_with_gc(ctx, &snapshot, |account, eq| {
                PreparedMap::from_insert(&snapshot, entry, account, eq)
            })?;
            commit_prepared_map(ctx, prepared)
        }
        HeapOp::MapRemove => {
            let key = arguments[1] as u64;
            let key_is_str = snapshot.key_is_str();
            let hash = hash_key(ctx, key, key_is_str)?;
            let prepared = prepare_map_with_gc(ctx, &snapshot, |account, eq| {
                PreparedMap::from_remove(&snapshot, hash, key, account, eq)
            })?;
            commit_prepared_map(ctx, prepared)
        }
        _ => Err(STATUS_INVALID_ROOT),
    }
}

fn prepare_map_with_gc(
    ctx: &mut HeapContext<'_>,
    base: &StoredMap,
    mut build: impl FnMut(
        &crate::ResourceAccount,
        &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<PreparedMap, u32>,
) -> Result<PreparedMap, u32> {
    let key_is_str = base.key_is_str();
    let account = ctx.heap().account().clone();
    let mut gc = GcEscalation::None;
    loop {
        let mut eq = |left: u64, right: u64| keys_equal(ctx, left, right, key_is_str);
        match build(&account, &mut eq) {
            Ok(prepared) => return Ok(prepared),
            Err(STATUS_HEAP_EXHAUSTED) => {
                if gc == GcEscalation::None
                    && (ctx.heap().heap.has_deferred_maps() || ctx.heap().heap.has_spare_buffers())
                {
                    ctx.drain_deferred_maps()?;
                    ctx.heap_mut().heap.drop_spare_buffer();
                    let mut eq2 = |left: u64, right: u64| keys_equal(ctx, left, right, key_is_str);
                    if let Ok(prepared) = build(&account, &mut eq2) {
                        return Ok(prepared);
                    }
                }
                if !ctx.collect_for_retry(&mut gc)? {
                    if base.len() >= crate::heap::map::MAX_MAP_ENTRIES {
                        ctx.record_limit(
                            "map_set",
                            crate::LimitKind::MapEntries,
                            (base.len() + 1) as u64,
                            crate::heap::map::MAX_MAP_ENTRIES as u64,
                            Some(base.len() as u64),
                        );
                    } else if base.subtree_bytes() >= crate::heap::map::MAX_MAP_BYTES {
                        ctx.record_limit(
                            "map_set",
                            crate::LimitKind::MapBytes,
                            base.subtree_bytes().saturating_add(64),
                            crate::heap::map::MAX_MAP_BYTES,
                            Some(base.subtree_bytes()),
                        );
                    } else {
                        ctx.record_slot_or_byte_exhausted("map_update", 64);
                    }
                    return Err(STATUS_HEAP_EXHAUSTED);
                }
            }
            Err(status) => return Err(status),
        }
    }
}
