use wings_abi::{
    HEAP_MAP_CONTAINS, HEAP_MAP_GET, HEAP_MAP_KEY_AT, HEAP_MAP_REMOVE, HEAP_MAP_SET,
    HEAP_MAP_VAL_AT, STATUS_HEAP_EXHAUSTED, STATUS_INVALID_ROOT, ScalarContext,
};

use crate::heap::map::{
    FNV_OFFSET, MAP_FLAG_KEY_STR, MAP_FLAG_VAL_REF, MapEntry, fnv1a_finish, fnv1a_update,
    hash_scalar_key,
};
use crate::heap::{PreparedMap, StoredMap};

use super::AotHeap;
use super::collect::collect_managed;
use super::ops::{heap_mut, heap_ref};

const MAP_FLAGS_MASK: u8 = MAP_FLAG_KEY_STR | MAP_FLAG_VAL_REF;
const STR_CHUNK: usize = 256;

unsafe fn hash_key(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
    key: u64,
    key_is_str: bool,
) -> Result<u64, u32> {
    if !key_is_str {
        return Ok(hash_scalar_key(key));
    }
    let mut offset = 0usize;
    let mut state = FNV_OFFSET;
    loop {
        crate::execution::runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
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

unsafe fn keys_equal(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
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
        crate::execution::runtime_checkpoint(context, true)?;
        let heap = unsafe { heap_ref(pointer) };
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

unsafe fn commit_prepared_map(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
    prepared: PreparedMap,
) -> Result<u64, u32> {
    let mut prepared = Some(prepared);
    for attempt in 0..2 {
        let mut cursor = 0;
        loop {
            crate::execution::runtime_checkpoint(context, true)?;
            let result = unsafe { heap_mut(pointer) }
                .heap
                .allocate_map_chunk(&mut prepared, &mut cursor);
            match result {
                Ok(Some(reference)) => return Ok(reference.encoded()),
                Ok(None) => {}
                Err(_) => break,
            }
        }
        if attempt == 0 {
            unsafe { collect_managed(context) }?;
        }
    }
    Err(STATUS_HEAP_EXHAUSTED)
}

pub(super) unsafe fn map_empty(context: &mut ScalarContext, flags: u64) -> Result<u64, u32> {
    let flags = u8::try_from(flags).map_err(|_| STATUS_INVALID_ROOT)?;
    if (flags & !MAP_FLAGS_MASK) != 0 {
        return Err(STATUS_INVALID_ROOT);
    }
    let pointer = context.heap_data.cast::<AotHeap>();
    unsafe { commit_prepared_map(context, pointer, PreparedMap::empty(flags)) }
}

pub(super) unsafe fn map_len(context: &mut ScalarContext, encoded: u64) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let heap = unsafe { heap_ref(pointer) };
    let reference = heap
        .heap
        .import_reference(encoded)
        .map_err(|_| STATUS_INVALID_ROOT)?;
    let map = heap.heap.map(reference).map_err(|_| STATUS_INVALID_ROOT)?;
    Ok(map.len() as u64)
}

fn lookup_result(operation: u32, found: Option<u64>) -> Result<u64, u32> {
    if operation == HEAP_MAP_CONTAINS {
        Ok(u64::from(found.is_some()))
    } else {
        found.ok_or(STATUS_INVALID_ROOT)
    }
}

pub(super) unsafe fn map_call(
    context: &mut ScalarContext,
    operation: u32,
    arguments: [i64; 3],
) -> Result<u64, u32> {
    let pointer = context.heap_data.cast::<AotHeap>();
    let map_encoded = arguments[0] as u64;
    if matches!(operation, HEAP_MAP_KEY_AT | HEAP_MAP_VAL_AT) {
        crate::execution::runtime_checkpoint(context, true)?;
    }
    let snapshot = {
        let heap = unsafe { heap_ref(pointer) };
        let reference = heap
            .heap
            .import_reference(map_encoded)
            .map_err(|_| STATUS_INVALID_ROOT)?;
        let stored = heap.heap.map(reference).map_err(|_| STATUS_INVALID_ROOT)?;
        if matches!(operation, HEAP_MAP_KEY_AT | HEAP_MAP_VAL_AT) {
            let index = usize::try_from(arguments[1]).map_err(|_| STATUS_INVALID_ROOT)?;
            let entry = if let Some(cached) = heap.map_iter_cached(map_encoded, index) {
                cached
            } else {
                let found = stored.entry_at(index).ok_or(STATUS_INVALID_ROOT)?;
                unsafe { heap_mut(pointer) }.set_map_iter_cache(map_encoded, index, found);
                found
            };
            return Ok(if operation == HEAP_MAP_KEY_AT {
                entry.key
            } else {
                entry.value
            });
        }
        if matches!(operation, HEAP_MAP_CONTAINS | HEAP_MAP_GET) && !stored.key_is_str() {
            let key = arguments[1] as u64;
            let found = stored.lookup(hash_scalar_key(key), key, &mut |left, right| {
                Ok(left == right)
            })?;
            return lookup_result(operation, found);
        }
        stored.snapshot()
    };
    match operation {
        HEAP_MAP_CONTAINS | HEAP_MAP_GET => {
            let key = arguments[1] as u64;
            let key_is_str = snapshot.key_is_str();
            let hash = unsafe { hash_key(context, pointer, key, key_is_str) }?;
            let mut eq = |left: u64, right: u64| unsafe {
                keys_equal(context, pointer, left, right, key_is_str)
            };
            lookup_result(operation, snapshot.lookup(hash, key, &mut eq)?)
        }
        HEAP_MAP_SET => {
            let key = arguments[1] as u64;
            let value = arguments[2] as u64;
            let key_is_str = snapshot.key_is_str();
            let val_is_ref = snapshot.val_is_ref();
            if key_is_str {
                let heap = unsafe { heap_mut(pointer) };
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
                let heap = unsafe { heap_mut(pointer) };
                let val_ref = heap
                    .heap
                    .import_reference(value)
                    .map_err(|_| STATUS_INVALID_ROOT)?;
                heap.heap.pin_shared(val_ref);
            }
            let hash = unsafe { hash_key(context, pointer, key, key_is_str) }?;
            let entry = MapEntry { hash, key, value };
            let prepared = unsafe { prepare_insert_with_gc(context, pointer, &snapshot, entry) }?;
            unsafe { commit_prepared_map(context, pointer, prepared) }
        }
        HEAP_MAP_REMOVE => {
            let key = arguments[1] as u64;
            let key_is_str = snapshot.key_is_str();
            let hash = unsafe { hash_key(context, pointer, key, key_is_str) }?;
            let prepared =
                unsafe { prepare_remove_with_gc(context, pointer, &snapshot, hash, key) }?;
            unsafe { commit_prepared_map(context, pointer, prepared) }
        }
        _ => Err(STATUS_INVALID_ROOT),
    }
}

unsafe fn prepare_insert_with_gc(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
    base: &StoredMap,
    entry: MapEntry,
) -> Result<PreparedMap, u32> {
    let key_is_str = base.key_is_str();
    let account = unsafe { heap_ref(pointer) }.account().clone();
    for attempt in 0..2 {
        let mut eq = |left: u64, right: u64| unsafe {
            keys_equal(context, pointer, left, right, key_is_str)
        };
        match PreparedMap::from_insert(base, entry, &account, &mut eq) {
            Ok(prepared) => return Ok(prepared),
            Err(STATUS_HEAP_EXHAUSTED) if attempt == 0 => {
                let heap = unsafe { heap_mut(pointer) };
                if heap.heap.has_spare_buffers() {
                    heap.heap.drop_spare_buffer();
                    let mut eq2 = |left: u64, right: u64| unsafe {
                        keys_equal(context, pointer, left, right, key_is_str)
                    };
                    if let Ok(prepared) = PreparedMap::from_insert(base, entry, &account, &mut eq2)
                    {
                        return Ok(prepared);
                    }
                }
                unsafe { collect_managed(context) }?;
            }
            Err(status) => return Err(status),
        }
    }
    Err(STATUS_HEAP_EXHAUSTED)
}

unsafe fn prepare_remove_with_gc(
    context: &mut ScalarContext,
    pointer: *mut AotHeap,
    base: &StoredMap,
    hash: u64,
    key: u64,
) -> Result<PreparedMap, u32> {
    let key_is_str = base.key_is_str();
    let account = unsafe { heap_ref(pointer) }.account().clone();
    for attempt in 0..2 {
        let mut eq = |left: u64, right: u64| unsafe {
            keys_equal(context, pointer, left, right, key_is_str)
        };
        match PreparedMap::from_remove(base, hash, key, &account, &mut eq) {
            Ok(prepared) => return Ok(prepared),
            Err(STATUS_HEAP_EXHAUSTED) if attempt == 0 => {
                let heap = unsafe { heap_mut(pointer) };
                if heap.heap.has_spare_buffers() {
                    heap.heap.drop_spare_buffer();
                    let mut eq2 = |left: u64, right: u64| unsafe {
                        keys_equal(context, pointer, left, right, key_is_str)
                    };
                    if let Ok(prepared) =
                        PreparedMap::from_remove(base, hash, key, &account, &mut eq2)
                    {
                        return Ok(prepared);
                    }
                }
                unsafe { collect_managed(context) }?;
            }
            Err(status) => return Err(status),
        }
    }
    Err(STATUS_HEAP_EXHAUSTED)
}
