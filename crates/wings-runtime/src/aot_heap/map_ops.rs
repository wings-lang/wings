//! Persistent HAMT `map<K, V>` heap operations with budgeted string-key
//! hashing/comparison and optional unique-slot in-place mutation.

use wings_abi::{HeapOp, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT};

#[cfg(feature = "transfer-probe")]
use crate::heap::InplaceOutcome;
use crate::heap::map::{
    MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry, StrMapHasher, hash_scalar_key,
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
    let mut hasher = StrMapHasher::new(ctx.heap().map_hash_seed());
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
            return Ok(hasher.finish());
        }
        let end = (offset + STR_CHUNK).min(bytes.len());
        hasher.update(&bytes[offset..end]);
        offset = end;
        if offset == bytes.len() {
            return Ok(hasher.finish());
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
    ctx.maybe_torture_gc()?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aot_heap::SharedAotLayouts;
    use crate::aot_heap::typed_map::{export_typed_map_root_charged, import_map_value};
    use crate::heap::map::{MapHashSeed, hash_str_key};
    use crate::message_values::TypedValue;
    use crate::{ResourceAccount, Resources};
    use wings_abi::{MapSchema, ScalarContext, SchemaSet, ValueType};

    fn make_str_int_heap(account: &ResourceAccount, seed: Option<MapHashSeed>) -> Box<AotHeap> {
        let layouts = SharedAotLayouts::build(SchemaSet::new(
            &[],
            &[],
            &[MapSchema {
                key: ValueType::StringRef,
                value: ValueType::Int,
            }],
        ))
        .unwrap();
        let mut heap = AotHeap::new_with_shared_layouts(account, 128, &layouts).unwrap();
        heap.set_map_hash_seed(seed).unwrap();
        heap
    }

    fn alloc_str(heap: &mut AotHeap, text: &str) -> u64 {
        let mut raw = heap.heap.prepare_bytes(text.len()).unwrap();
        raw.as_mut_vec().extend_from_slice(text.as_bytes());
        let mut pending = Some(raw);
        let mut cursor = 0;
        loop {
            if let Some(r) = heap
                .heap
                .allocate_string_chunk(&mut pending, text.chars().count(), &mut cursor)
                .unwrap()
            {
                return r.encoded();
            }
        }
    }

    fn with_ctx<R>(heap: &mut AotHeap, steps: u64, f: impl FnOnce(&mut HeapContext<'_>) -> R) -> R {
        let control = std::sync::atomic::AtomicU32::new(0);
        let mut context = ScalarContext {
            control: &control,
            remaining_steps: steps,
            slice_remaining: steps,
            heap_data: std::ptr::from_mut(heap).cast(),
            ..ScalarContext::default()
        };
        // SAFETY: `context.heap_data` points to `heap` and `control` is valid for the closure.
        let mut ctx = unsafe { HeapContext::new(&mut context) }.unwrap();
        f(&mut ctx)
    }

    #[test]
    fn seeded_string_maps_handle_long_chunked_keys_snapshots_and_cross_actor_different_seeds() {
        let limits = Resources {
            bytes: 16 << 20,
            processes: 4,
            messages: 64,
            requests: 16,
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let sender_acc = tenant.process_accounted(limits).unwrap();
        let receiver_acc = tenant.process_accounted(limits).unwrap();

        let seed_a = MapHashSeed::from_u64(0x1111_2222);
        let seed_b = MapHashSeed::from_u64(0x9999_aaaa);
        let mut sender = make_str_int_heap(&sender_acc, Some(seed_a));
        let mut receiver = make_str_int_heap(&receiver_acc, Some(seed_b));

        // Keys spanning multiple `STR_CHUNK` (256 B) boundaries plus short keys.
        let long_a = format!("{}-alpha", "a".repeat(600));
        let long_b = format!("{}-beta", "a".repeat(600));
        let short_k = "short".to_string();
        assert_ne!(
            hash_str_key(seed_a, long_a.as_bytes()),
            hash_str_key(seed_b, long_a.as_bytes())
        );

        let k_long_a = alloc_str(&mut sender, &long_a);
        let k_long_b = alloc_str(&mut sender, &long_b);
        let k_short = alloc_str(&mut sender, &short_k);

        let m0 = with_ctx(&mut sender, 10_000, |ctx| {
            map_empty(ctx, u64::from(MAP_FLAG_KEY_STR)).unwrap()
        });
        let m1 = with_ctx(&mut sender, 10_000, |ctx| {
            map_call(
                ctx,
                HeapOp::MapSet,
                [m0 as i64, k_long_a as i64, 101],
                false,
            )
            .unwrap()
        });
        let m2 = with_ctx(&mut sender, 10_000, |ctx| {
            map_call(
                ctx,
                HeapOp::MapSet,
                [m1 as i64, k_long_b as i64, 202],
                false,
            )
            .unwrap()
        });
        let m3 = with_ctx(&mut sender, 10_000, |ctx| {
            map_call(ctx, HeapOp::MapSet, [m2 as i64, k_short as i64, 303], false).unwrap()
        });

        // Preemption checkpoint must fire when step budget is too small for a multi-chunk key.
        let control = std::sync::atomic::AtomicU32::new(0);
        let mut ctx_raw = ScalarContext {
            control: &control,
            remaining_steps: 1,
            slice_remaining: 1,
            heap_data: std::ptr::from_mut(&mut *sender).cast(),
            ..ScalarContext::default()
        };
        // SAFETY: `ctx_raw` references live `sender` and `control`.
        let mut tiny_ctx = unsafe { HeapContext::new(&mut ctx_raw) }.unwrap();
        let preempt = hash_key(&mut tiny_ctx, k_long_a, true);
        assert!(
            preempt.is_err(),
            "multi-chunk string key hash must respect step budget"
        );

        // Snapshot `m1` must remain immutable and queryable alongside `m3`.
        assert_eq!(
            with_ctx(&mut sender, 10_000, |ctx| {
                map_call(ctx, HeapOp::MapGet, [m1 as i64, k_long_a as i64, 0], false).unwrap()
            }),
            101
        );
        assert_eq!(
            with_ctx(&mut sender, 10_000, |ctx| {
                map_call(
                    ctx,
                    HeapOp::MapContains,
                    [m1 as i64, k_long_b as i64, 0],
                    false,
                )
                .unwrap()
            }),
            0
        );

        // Cross-actor round-trip: export from `sender` (seed_a) and import into `receiver` (seed_b).
        let export_ctrl = std::sync::atomic::AtomicU32::new(0);
        let mut export_ctx = ScalarContext {
            control: &export_ctrl,
            remaining_steps: 100_000,
            slice_remaining: 100_000,
            heap_data: std::ptr::from_mut(&mut *sender).cast(),
            ..ScalarContext::default()
        };
        // SAFETY: `export_ctx` points to valid `sender` and `export_ctrl`.
        let (exported, _stats, _charge) = unsafe {
            export_typed_map_root_charged(&mut export_ctx, m3 as i64, STATUS_HEAP_EXHAUSTED, None)
        }
        .unwrap();
        let TypedValue::Map(entries) = exported else {
            panic!("string-key map must export as TypedValue::Map");
        };
        let recv_map = with_ctx(&mut receiver, 100_000, |ctx| {
            import_map_value(ctx, 0, &entries, 0).unwrap() as u64
        });

        let rk_long_a = alloc_str(&mut receiver, &long_a);
        let rk_long_b = alloc_str(&mut receiver, &long_b);
        let rk_short = alloc_str(&mut receiver, &short_k);
        assert_eq!(
            with_ctx(&mut receiver, 10_000, |ctx| {
                map_call(
                    ctx,
                    HeapOp::MapGet,
                    [recv_map as i64, rk_long_a as i64, 0],
                    false,
                )
                .unwrap()
            }),
            101
        );
        assert_eq!(
            with_ctx(&mut receiver, 10_000, |ctx| {
                map_call(
                    ctx,
                    HeapOp::MapGet,
                    [recv_map as i64, rk_long_b as i64, 0],
                    false,
                )
                .unwrap()
            }),
            202
        );
        assert_eq!(
            with_ctx(&mut receiver, 10_000, |ctx| {
                map_call(
                    ctx,
                    HeapOp::MapGet,
                    [recv_map as i64, rk_short as i64, 0],
                    false,
                )
                .unwrap()
            }),
            303
        );

        drop((_charge, sender, receiver, sender_acc, receiver_acc, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn forced_collision_node_supports_string_keys_insert_lookup_snapshot_and_remove() {
        let limits = Resources {
            bytes: 8 << 20,
            processes: 2,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let acc = tenant.process_accounted(limits).unwrap();
        let mut heap = make_str_int_heap(&acc, Some(MapHashSeed::from_u64(42)));

        let k1 = alloc_str(&mut heap, "collide-one");
        let k2 = alloc_str(&mut heap, "collide-two");
        let k3 = alloc_str(&mut heap, "collide-three");
        let forced_hash = 0xdead_beef_cafe_babe_u64;

        let insert_forced = |h: &mut AotHeap, base: u64, key: u64, val: u64| -> u64 {
            with_ctx(h, 10_000, |ctx| {
                let snap = {
                    let r = ctx.heap().heap.import_reference(base).unwrap();
                    ctx.heap().heap.map(r).unwrap().snapshot()
                };
                let entry = MapEntry {
                    hash: forced_hash,
                    key,
                    value: val,
                };
                let prepared = prepare_map_with_gc(ctx, &snap, |account, eq| {
                    PreparedMap::from_insert(&snap, entry, account, eq)
                })
                .unwrap();
                commit_prepared_map(ctx, prepared).unwrap()
            })
        };

        let m0 = with_ctx(&mut heap, 10_000, |ctx| {
            map_empty(ctx, u64::from(MAP_FLAG_KEY_STR)).unwrap()
        });
        let m1 = insert_forced(&mut heap, m0, k1, 10);
        let m2 = insert_forced(&mut heap, m1, k2, 20);
        let m3 = insert_forced(&mut heap, m2, k3, 30);

        let lookup_forced = |h: &mut AotHeap, map_enc: u64, key: u64| -> Option<u64> {
            with_ctx(h, 10_000, |ctx| {
                let snap = {
                    let r = ctx.heap().heap.import_reference(map_enc).unwrap();
                    ctx.heap().heap.map(r).unwrap().snapshot()
                };
                let mut eq = |l: u64, r: u64| keys_equal(ctx, l, r, true);
                snap.lookup(forced_hash, key, &mut eq).unwrap()
            })
        };
        assert_eq!(lookup_forced(&mut heap, m3, k1), Some(10));
        assert_eq!(lookup_forced(&mut heap, m3, k2), Some(20));
        assert_eq!(lookup_forced(&mut heap, m3, k3), Some(30));

        // Remove middle key from collision node; snapshot `m3` must remain intact.
        let m4 = with_ctx(&mut heap, 10_000, |ctx| {
            let snap = {
                let r = ctx.heap().heap.import_reference(m3).unwrap();
                ctx.heap().heap.map(r).unwrap().snapshot()
            };
            let prepared = prepare_map_with_gc(ctx, &snap, |account, eq| {
                PreparedMap::from_remove(&snap, forced_hash, k2, account, eq)
            })
            .unwrap();
            commit_prepared_map(ctx, prepared).unwrap()
        });
        assert_eq!(lookup_forced(&mut heap, m4, k1), Some(10));
        assert_eq!(lookup_forced(&mut heap, m4, k2), None);
        assert_eq!(lookup_forced(&mut heap, m4, k3), Some(30));
        assert_eq!(lookup_forced(&mut heap, m3, k2), Some(20));

        drop((heap, acc, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }
}
