use super::map::{
    FLAT_MAP_MAX_ENTRIES, HAMT_WIDTH, HamtNodeRef, MapEntry, NodeKind, bucket, next_shift,
};
use crate::ResourceAccount;

fn merge_two_entries(
    first: MapEntry,
    second: MapEntry,
    shift: u32,
    account: &ResourceAccount,
    new_bytes: &mut u64,
) -> Result<HamtNodeRef, u32> {
    if shift >= 64 {
        return HamtNodeRef::new_collision(first.hash, &[first, second], account, new_bytes);
    }
    let b1 = bucket(first.hash, shift);
    let b2 = bucket(second.hash, shift);
    if b1 == b2 {
        let sub = merge_two_entries(first, second, next_shift(shift), account, new_bytes)?;
        HamtNodeRef::new_branch_from_init(1u32 << b1, 0, 0, 1, account, new_bytes, |_, children| {
            children[0].write(sub);
        })
    } else {
        let bitmap = (1u32 << b1) | (1u32 << b2);
        let (low, high) = if b1 < b2 {
            (first, second)
        } else {
            (second, first)
        };
        HamtNodeRef::new_branch_from_init(bitmap, bitmap, 2, 0, account, new_bytes, |entries, _| {
            entries[0].write(low);
            entries[1].write(high);
        })
    }
}

/// Builds an immutable HAMT node directly from a deduplicated slice of
/// `MapEntry` values in place via radix partitioning (zero temporary heap
/// allocations) while checking preemption budgets periodically.
///
/// On failure (budget exhausted, cancelled, or quota exhausted), already-built
/// subtrees are moved into `rollback_roots` so the top-level caller can release
/// at most one chunk synchronously and offload the remainder to the bounded
/// `HamtReaper` without recursive stack-drop stalls.
pub(super) fn build_hamt_bulk(
    entries: &mut [MapEntry],
    shift: u32,
    account: &ResourceAccount,
    new_bytes: &mut u64,
    rollback_roots: &mut Vec<HamtNodeRef>,
    checkpoint: &mut dyn FnMut() -> Result<(), u32>,
) -> Result<HamtNodeRef, u32> {
    checkpoint()?;
    if entries.len() <= FLAT_MAP_MAX_ENTRIES {
        return HamtNodeRef::new_flat(entries, account, new_bytes);
    }
    if shift >= 64 {
        return HamtNodeRef::new_collision(entries[0].hash, entries, account, new_bytes);
    }
    let mut bucket_counts = [0u32; HAMT_WIDTH];
    for (index, entry) in entries.iter().enumerate() {
        if index != 0 && (index & 63) == 0 {
            checkpoint()?;
        }
        bucket_counts[bucket(entry.hash, shift) as usize] += 1;
    }
    let mut bitmap = 0u32;
    let mut entry_bitmap = 0u32;
    let mut entry_count = 0usize;
    let mut child_count = 0usize;
    let mut starts = [0usize; HAMT_WIDTH];
    let mut offset = 0usize;
    for (slot_idx, &cnt) in bucket_counts.iter().enumerate() {
        starts[slot_idx] = offset;
        offset += cnt as usize;
        if cnt > 0 {
            bitmap |= 1u32 << slot_idx;
            if cnt == 1 {
                entry_bitmap |= 1u32 << slot_idx;
                entry_count += 1;
            } else {
                child_count += 1;
            }
        }
    }
    // In-place American Flag radix partition: O(N) swaps, zero auxiliary heap.
    let mut next_write = starts;
    let mut steps = 0usize;
    for b in 0..HAMT_WIDTH {
        let end = starts[b] + bucket_counts[b] as usize;
        while next_write[b] < end {
            let i = next_write[b];
            let target = bucket(entries[i].hash, shift) as usize;
            if target == b {
                next_write[b] += 1;
            } else {
                let dst = next_write[target];
                entries.swap(i, dst);
                next_write[target] += 1;
            }
            steps += 1;
            if (steps & 63) == 0 {
                checkpoint()?;
            }
        }
    }
    let mut staged_entries = [MapEntry {
        hash: 0,
        key: 0,
        value: 0,
    }; HAMT_WIDTH];
    let mut staged_children: [Option<HamtNodeRef>; HAMT_WIDTH] = [const { None }; HAMT_WIDTH];
    let mut entry_idx = 0usize;
    let mut child_idx = 0usize;
    for (nibble, &cnt) in bucket_counts.iter().enumerate() {
        if cnt == 0 {
            continue;
        }
        let start = starts[nibble];
        let end = start + cnt as usize;
        if cnt == 1 {
            staged_entries[entry_idx] = entries[start];
            entry_idx += 1;
        } else {
            match build_hamt_bulk(
                &mut entries[start..end],
                next_shift(shift),
                account,
                new_bytes,
                rollback_roots,
                checkpoint,
            ) {
                Ok(sub) => {
                    staged_children[child_idx] = Some(sub);
                    child_idx += 1;
                }
                Err(status) => {
                    for child in &mut staged_children[..child_idx] {
                        if let Some(node) = child.take() {
                            rollback_roots.push(node);
                        }
                    }
                    return Err(status);
                }
            }
        }
    }
    let built = HamtNodeRef::new_branch_from_init(
        bitmap,
        entry_bitmap,
        entry_count,
        child_count,
        account,
        new_bytes,
        |dst_entries, dst_children| {
            for (target, entry) in dst_entries.iter_mut().zip(&staged_entries[..entry_count]) {
                target.write(*entry);
            }
            for (target, child) in dst_children
                .iter_mut()
                .zip(&mut staged_children[..child_count])
            {
                target.write(child.take().expect("staged child"));
            }
        },
    );
    if built.is_err() {
        for child in &mut staged_children[..child_idx] {
            if let Some(node) = child.take() {
                rollback_roots.push(node);
            }
        }
    }
    built
}

fn build_branch_from_entries(
    entries: &[MapEntry],
    shift: u32,
    account: &ResourceAccount,
    new_bytes: &mut u64,
) -> Result<HamtNodeRef, u32> {
    if shift >= 64 {
        return HamtNodeRef::new_collision(entries[0].hash, entries, account, new_bytes);
    }
    let mut bucket_counts = [0u8; HAMT_WIDTH];
    for &entry in entries {
        bucket_counts[bucket(entry.hash, shift) as usize] += 1;
    }
    let mut bitmap = 0u32;
    let mut entry_bitmap = 0u32;
    let mut entry_count = 0usize;
    let mut child_count = 0usize;
    for (slot_idx, &cnt) in bucket_counts.iter().enumerate() {
        if cnt > 0 {
            bitmap |= 1u32 << slot_idx;
            if cnt == 1 {
                entry_bitmap |= 1u32 << slot_idx;
                entry_count += 1;
            } else {
                child_count += 1;
            }
        }
    }
    // Build children into stack buffers (max 32 slots, zero heap allocation for staging).
    let mut staged_entries = [MapEntry {
        hash: 0,
        key: 0,
        value: 0,
    }; HAMT_WIDTH];
    let mut staged_children: [Option<HamtNodeRef>; HAMT_WIDTH] = [const { None }; HAMT_WIDTH];
    let mut entry_idx = 0usize;
    let mut child_idx = 0usize;
    let mut tmp = [MapEntry {
        hash: 0,
        key: 0,
        value: 0,
    }; FLAT_MAP_MAX_ENTRIES + 1];
    for (nibble, &cnt) in bucket_counts.iter().enumerate() {
        if cnt == 0 {
            continue;
        }
        let mut len = 0usize;
        for &entry in entries {
            if bucket(entry.hash, shift) as usize == nibble {
                tmp[len] = entry;
                len += 1;
            }
        }
        if len == 1 {
            staged_entries[entry_idx] = tmp[0];
            entry_idx += 1;
        } else {
            let sub =
                build_branch_from_entries(&tmp[..len], next_shift(shift), account, new_bytes)?;
            staged_children[child_idx] = Some(sub);
            child_idx += 1;
        }
    }
    HamtNodeRef::new_branch_from_init(
        bitmap,
        entry_bitmap,
        entry_count,
        child_count,
        account,
        new_bytes,
        |dst_entries, dst_children| {
            for (target, entry) in dst_entries.iter_mut().zip(&staged_entries[..entry_count]) {
                target.write(*entry);
            }
            for (target, child) in dst_children
                .iter_mut()
                .zip(&mut staged_children[..child_count])
            {
                target.write(child.take().expect("staged child"));
            }
        },
    )
}

pub(super) fn insert_into_node(
    node: &HamtNodeRef,
    entry: MapEntry,
    shift: u32,
    account: &ResourceAccount,
    new_bytes: &mut u64,
    eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
) -> Result<(HamtNodeRef, bool), u32> {
    match node.kind() {
        NodeKind::Flat => {
            let entries = node.entries();
            let mut buf = [MapEntry {
                hash: 0,
                key: 0,
                value: 0,
            }; FLAT_MAP_MAX_ENTRIES + 1];
            let len = entries.len();
            buf[..len].copy_from_slice(entries);
            for slot in &mut buf[..len] {
                if slot.hash == entry.hash && eq(slot.key, entry.key)? {
                    *slot = entry;
                    let built = HamtNodeRef::new_flat(&buf[..len], account, new_bytes)?;
                    return Ok((built, false));
                }
            }
            buf[len] = entry;
            let new_len = len + 1;
            let built = if new_len <= FLAT_MAP_MAX_ENTRIES {
                HamtNodeRef::new_flat(&buf[..new_len], account, new_bytes)?
            } else {
                build_branch_from_entries(&buf[..new_len], shift, account, new_bytes)?
            };
            Ok((built, true))
        }
        NodeKind::Branch => {
            let bitmap = node.bitmap();
            let entry_bitmap = node.entry_bitmap();
            let child_bitmap = bitmap & !entry_bitmap;
            let entries = node.branch_entries();
            let children = node.branch_children();
            let bit = 1u32 << bucket(entry.hash, shift);
            if (bitmap & bit) == 0 {
                let entry_idx = (entry_bitmap & (bit - 1)).count_ones() as usize;
                let built = HamtNodeRef::new_branch_from_init(
                    bitmap | bit,
                    entry_bitmap | bit,
                    entries.len() + 1,
                    children.len(),
                    account,
                    new_bytes,
                    |dst_entries, dst_children| {
                        for i in 0..entry_idx {
                            dst_entries[i].write(entries[i]);
                        }
                        dst_entries[entry_idx].write(entry);
                        for i in entry_idx..entries.len() {
                            dst_entries[i + 1].write(entries[i]);
                        }
                        for (target, child) in dst_children.iter_mut().zip(children) {
                            target.write(child.clone());
                        }
                    },
                )?;
                return Ok((built, true));
            }
            if entry_bitmap & bit != 0 {
                let idx = (entry_bitmap & (bit - 1)).count_ones() as usize;
                let existing = entries[idx];
                if existing.hash == entry.hash && eq(existing.key, entry.key)? {
                    let built = HamtNodeRef::new_branch_from_init(
                        bitmap,
                        entry_bitmap,
                        entries.len(),
                        children.len(),
                        account,
                        new_bytes,
                        |dst_entries, dst_children| {
                            for (i, &slot) in entries.iter().enumerate() {
                                dst_entries[i].write(if i == idx { entry } else { slot });
                            }
                            for (target, child) in dst_children.iter_mut().zip(children) {
                                target.write(child.clone());
                            }
                        },
                    )?;
                    return Ok((built, false));
                }
                let sub =
                    merge_two_entries(existing, entry, next_shift(shift), account, new_bytes)?;
                let child_idx = (child_bitmap & (bit - 1)).count_ones() as usize;
                let built = HamtNodeRef::new_branch_from_init(
                    bitmap,
                    entry_bitmap & !bit,
                    entries.len() - 1,
                    children.len() + 1,
                    account,
                    new_bytes,
                    |dst_entries, dst_children| {
                        let mut e = 0;
                        for (i, &slot) in entries.iter().enumerate() {
                            if i != idx {
                                dst_entries[e].write(slot);
                                e += 1;
                            }
                        }
                        for i in 0..child_idx {
                            dst_children[i].write(children[i].clone());
                        }
                        dst_children[child_idx].write(sub);
                        for i in child_idx..children.len() {
                            dst_children[i + 1].write(children[i].clone());
                        }
                    },
                )?;
                return Ok((built, true));
            }
            let idx = (child_bitmap & (bit - 1)).count_ones() as usize;
            let (new_sub, added) = insert_into_node(
                &children[idx],
                entry,
                next_shift(shift),
                account,
                new_bytes,
                eq,
            )?;
            let mut replacement = Some(new_sub);
            let built = HamtNodeRef::new_branch_from_init(
                bitmap,
                entry_bitmap,
                entries.len(),
                children.len(),
                account,
                new_bytes,
                |dst_entries, dst_children| {
                    for (target, &slot) in dst_entries.iter_mut().zip(entries) {
                        target.write(slot);
                    }
                    for (i, child) in children.iter().enumerate() {
                        if i == idx {
                            dst_children[i].write(replacement.take().expect("replacement child"));
                        } else {
                            dst_children[i].write(child.clone());
                        }
                    }
                },
            )?;
            Ok((built, added))
        }
        NodeKind::Collision => {
            let node_hash = node.collision_hash();
            if node_hash != entry.hash {
                return Err(wings_abi::STATUS_INVALID_ROOT);
            }
            let entries = node.entries();
            let mut next = Vec::new();
            next.try_reserve_exact(entries.len() + 1)
                .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
            next.extend_from_slice(entries);
            for slot in &mut next {
                if eq(slot.key, entry.key)? {
                    *slot = entry;
                    let built = HamtNodeRef::new_collision(node_hash, &next, account, new_bytes)?;
                    return Ok((built, false));
                }
            }
            next.push(entry);
            let built = HamtNodeRef::new_collision(node_hash, &next, account, new_bytes)?;
            Ok((built, true))
        }
    }
}

/// Rebuilds the path to an existing key below a shared node without mutating
/// that node or its descendants. Returns `Ok(None)` when the key is absent so
/// the caller can fall back without allocating. The second tuple item is the
/// number of newly allocated nodes.
pub(super) fn replace_shared_path(
    node: &HamtNodeRef,
    replacement: MapEntry,
    shift: u32,
    account: &ResourceAccount,
    new_bytes: &mut u64,
    eq: &mut impl FnMut(u64, u64) -> bool,
) -> Result<Option<(HamtNodeRef, u32)>, u32> {
    match node.kind() {
        NodeKind::Flat => {
            let entries = node.entries();
            let Some(index) = entries
                .iter()
                .position(|entry| entry.hash == replacement.hash && eq(entry.key, replacement.key))
            else {
                return Ok(None);
            };
            let mut buf = [MapEntry {
                hash: 0,
                key: 0,
                value: 0,
            }; FLAT_MAP_MAX_ENTRIES + 1];
            buf[..entries.len()].copy_from_slice(entries);
            buf[index].value = replacement.value;
            let built = HamtNodeRef::new_flat(&buf[..entries.len()], account, new_bytes)?;
            Ok(Some((built, 1)))
        }
        NodeKind::Collision => {
            let entries = node.entries();
            let Some(index) = entries
                .iter()
                .position(|entry| entry.hash == replacement.hash && eq(entry.key, replacement.key))
            else {
                return Ok(None);
            };
            let mut next = Vec::new();
            next.try_reserve_exact(entries.len())
                .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
            next.extend_from_slice(entries);
            next[index].value = replacement.value;
            let built =
                HamtNodeRef::new_collision(node.collision_hash(), &next, account, new_bytes)?;
            Ok(Some((built, 1)))
        }
        NodeKind::Branch => {
            let bitmap = node.bitmap();
            let entry_bitmap = node.entry_bitmap();
            let child_bitmap = bitmap & !entry_bitmap;
            let entries = node.branch_entries();
            let children = node.branch_children();
            let bit = 1u32 << bucket(replacement.hash, shift);
            if bitmap & bit == 0 {
                return Ok(None);
            }
            if entry_bitmap & bit != 0 {
                let index = (entry_bitmap & (bit - 1)).count_ones() as usize;
                let existing = entries[index];
                if existing.hash != replacement.hash || !eq(existing.key, replacement.key) {
                    return Ok(None);
                }
                let updated = MapEntry {
                    value: replacement.value,
                    ..existing
                };
                let built = HamtNodeRef::new_branch_from_init(
                    bitmap,
                    entry_bitmap,
                    entries.len(),
                    children.len(),
                    account,
                    new_bytes,
                    |dst_entries, dst_children| {
                        for (i, &slot) in entries.iter().enumerate() {
                            dst_entries[i].write(if i == index { updated } else { slot });
                        }
                        for (target, child) in dst_children.iter_mut().zip(children) {
                            target.write(child.clone());
                        }
                    },
                )?;
                Ok(Some((built, 1)))
            } else {
                let index = (child_bitmap & (bit - 1)).count_ones() as usize;
                let Some((new_child, copied)) = replace_shared_path(
                    &children[index],
                    replacement,
                    next_shift(shift),
                    account,
                    new_bytes,
                    eq,
                )?
                else {
                    return Ok(None);
                };
                let mut replacement_child = Some(new_child);
                let built = HamtNodeRef::new_branch_from_init(
                    bitmap,
                    entry_bitmap,
                    entries.len(),
                    children.len(),
                    account,
                    new_bytes,
                    |dst_entries, dst_children| {
                        for (target, &slot) in dst_entries.iter_mut().zip(entries) {
                            target.write(slot);
                        }
                        for (i, child) in children.iter().enumerate() {
                            if i == index {
                                dst_children[i]
                                    .write(replacement_child.take().expect("replacement child"));
                            } else {
                                dst_children[i].write(child.clone());
                            }
                        }
                    },
                )?;
                Ok(Some((built, copied + 1)))
            }
        }
    }
}
