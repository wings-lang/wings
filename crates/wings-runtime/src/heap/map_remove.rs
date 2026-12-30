use super::map::{HamtNodeRef, MapEntry, NodeKind, bucket, next_shift};
use crate::ResourceAccount;

pub(super) enum RemoveOutcome {
    Unchanged,
    RemovedEmpty,
    SingleEntry(MapEntry),
    Updated(HamtNodeRef),
}

enum SlotReplacement {
    Entry(MapEntry),
    Sub(HamtNodeRef),
}

fn drop_branch_slot(
    node: &HamtNodeRef,
    bit: u32,
    account: &ResourceAccount,
    new_bytes: &mut u64,
) -> Result<RemoveOutcome, u32> {
    let bitmap = node.bitmap();
    let entry_bitmap = node.entry_bitmap();
    let child_bitmap = bitmap & !entry_bitmap;
    let entries = node.branch_entries();
    let children = node.branch_children();
    let len = bitmap.count_ones() as usize;
    if len == 1 {
        return Ok(RemoveOutcome::RemovedEmpty);
    }
    if len == 2 {
        let other = bitmap & !bit;
        if entry_bitmap & other != 0 {
            let index = (entry_bitmap & (other - 1)).count_ones() as usize;
            return Ok(RemoveOutcome::SingleEntry(entries[index]));
        }
    }
    let removed_entry = entry_bitmap & bit != 0;
    let entry_index = (entry_bitmap & (bit - 1)).count_ones() as usize;
    let child_index = (child_bitmap & (bit - 1)).count_ones() as usize;
    let new_entry_bitmap = if removed_entry {
        entry_bitmap & !bit
    } else {
        entry_bitmap
    };
    let built = HamtNodeRef::new_branch_from_init(
        bitmap & !bit,
        new_entry_bitmap,
        entries.len() - usize::from(removed_entry),
        children.len() - usize::from(!removed_entry),
        account,
        new_bytes,
        |dst_entries, dst_children| {
            let mut e = 0;
            for (i, &entry) in entries.iter().enumerate() {
                if !(removed_entry && i == entry_index) {
                    dst_entries[e].write(entry);
                    e += 1;
                }
            }
            let mut c = 0;
            for (i, child) in children.iter().enumerate() {
                if !(!removed_entry && i == child_index) {
                    dst_children[c].write(child.clone());
                    c += 1;
                }
            }
        },
    )?;
    Ok(RemoveOutcome::Updated(built))
}

fn replace_branch_slot(
    node: &HamtNodeRef,
    bit: u32,
    replacement: SlotReplacement,
    account: &ResourceAccount,
    new_bytes: &mut u64,
) -> Result<RemoveOutcome, u32> {
    let bitmap = node.bitmap();
    let entry_bitmap = node.entry_bitmap();
    let child_bitmap = bitmap & !entry_bitmap;
    let entries = node.branch_entries();
    let children = node.branch_children();
    let child_index = (child_bitmap & (bit - 1)).count_ones() as usize;
    match replacement {
        SlotReplacement::Entry(sole) => {
            let entry_index = (entry_bitmap & (bit - 1)).count_ones() as usize;
            let built = HamtNodeRef::new_branch_from_init(
                bitmap,
                entry_bitmap | bit,
                entries.len() + 1,
                children.len() - 1,
                account,
                new_bytes,
                |dst_entries, dst_children| {
                    for i in 0..entry_index {
                        dst_entries[i].write(entries[i]);
                    }
                    dst_entries[entry_index].write(sole);
                    for i in entry_index..entries.len() {
                        dst_entries[i + 1].write(entries[i]);
                    }
                    let mut c = 0;
                    for (i, child) in children.iter().enumerate() {
                        if i != child_index {
                            dst_children[c].write(child.clone());
                            c += 1;
                        }
                    }
                },
            )?;
            Ok(RemoveOutcome::Updated(built))
        }
        SlotReplacement::Sub(sub) => {
            let mut sub = Some(sub);
            let built = HamtNodeRef::new_branch_from_init(
                bitmap,
                entry_bitmap,
                entries.len(),
                children.len(),
                account,
                new_bytes,
                |dst_entries, dst_children| {
                    for (target, &entry) in dst_entries.iter_mut().zip(entries) {
                        target.write(entry);
                    }
                    for (i, child) in children.iter().enumerate() {
                        if i == child_index {
                            dst_children[i].write(sub.take().expect("replacement child"));
                        } else {
                            dst_children[i].write(child.clone());
                        }
                    }
                },
            )?;
            Ok(RemoveOutcome::Updated(built))
        }
    }
}

pub(super) fn remove_from_node(
    node: &HamtNodeRef,
    hash: u64,
    key: u64,
    shift: u32,
    account: &ResourceAccount,
    new_bytes: &mut u64,
    eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
) -> Result<RemoveOutcome, u32> {
    match node.kind() {
        NodeKind::Flat => {
            let entries = node.entries();
            let mut found = None;
            for (i, entry) in entries.iter().enumerate() {
                if entry.hash == hash && eq(entry.key, key)? {
                    found = Some(i);
                    break;
                }
            }
            let Some(pos) = found else {
                return Ok(RemoveOutcome::Unchanged);
            };
            if entries.len() == 1 {
                return Ok(RemoveOutcome::RemovedEmpty);
            }
            let mut buf = [MapEntry {
                hash: 0,
                key: 0,
                value: 0,
            }; 8];
            let new_len = entries.len() - 1;
            buf[..pos].copy_from_slice(&entries[..pos]);
            buf[pos..new_len].copy_from_slice(&entries[pos + 1..]);
            let built = HamtNodeRef::new_flat(&buf[..new_len], account, new_bytes)?;
            Ok(RemoveOutcome::Updated(built))
        }
        NodeKind::Branch => {
            let bitmap = node.bitmap();
            let entry_bitmap = node.entry_bitmap();
            let bit = 1u32 << bucket(hash, shift);
            if (bitmap & bit) == 0 {
                return Ok(RemoveOutcome::Unchanged);
            }
            if entry_bitmap & bit != 0 {
                let idx = (entry_bitmap & (bit - 1)).count_ones() as usize;
                let existing = node.branch_entries()[idx];
                if existing.hash != hash || !eq(existing.key, key)? {
                    return Ok(RemoveOutcome::Unchanged);
                }
                drop_branch_slot(node, bit, account, new_bytes)
            } else {
                let child_bitmap = bitmap & !entry_bitmap;
                let idx = (child_bitmap & (bit - 1)).count_ones() as usize;
                let sub = &node.branch_children()[idx];
                match remove_from_node(sub, hash, key, next_shift(shift), account, new_bytes, eq)? {
                    RemoveOutcome::Unchanged => Ok(RemoveOutcome::Unchanged),
                    RemoveOutcome::RemovedEmpty => drop_branch_slot(node, bit, account, new_bytes),
                    RemoveOutcome::SingleEntry(sole) if bitmap.count_ones() == 1 => {
                        Ok(RemoveOutcome::SingleEntry(sole))
                    }
                    RemoveOutcome::SingleEntry(sole) => replace_branch_slot(
                        node,
                        bit,
                        SlotReplacement::Entry(sole),
                        account,
                        new_bytes,
                    ),
                    RemoveOutcome::Updated(new_sub) => replace_branch_slot(
                        node,
                        bit,
                        SlotReplacement::Sub(new_sub),
                        account,
                        new_bytes,
                    ),
                }
            }
        }
        NodeKind::Collision => {
            let node_hash = node.collision_hash();
            if node_hash != hash {
                return Ok(RemoveOutcome::Unchanged);
            }
            let entries = node.entries();
            let mut found = None;
            for (i, entry) in entries.iter().enumerate() {
                if eq(entry.key, key)? {
                    found = Some(i);
                    break;
                }
            }
            let Some(pos) = found else {
                return Ok(RemoveOutcome::Unchanged);
            };
            if entries.len() == 1 {
                return Ok(RemoveOutcome::RemovedEmpty);
            }
            if entries.len() == 2 {
                return Ok(RemoveOutcome::SingleEntry(entries[1 - pos]));
            }
            let mut next = Vec::new();
            next.try_reserve_exact(entries.len() - 1)
                .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
            next.extend_from_slice(&entries[..pos]);
            next.extend_from_slice(&entries[pos + 1..]);
            let built = HamtNodeRef::new_collision(node_hash, &next, account, new_bytes)?;
            Ok(RemoveOutcome::Updated(built))
        }
    }
}

/// Releases unreachable map nodes synchronously, refunding each freed node's
/// physical owner strictly after deallocation. Returns the bytes refunded to
/// `local_account` (if provided).
pub(super) fn release_map_nodes(
    root: Option<HamtNodeRef>,
    local_account: Option<&ResourceAccount>,
) -> u64 {
    let mut deferred = Vec::new();
    release_map_nodes_chunk(root, usize::MAX, local_account, &mut deferred)
}

/// Releases up to `limit` unreachable HAMT nodes starting from `root`, pushing
/// any remaining frontier nodes onto `deferred` for incremental cleanup.
/// Small trees (`<= limit` nodes) complete on the stack with zero heap allocation.
/// Each freed node refunds its physical owner immediately after deallocation;
/// the return value counts bytes refunded to `local_account` for `RecordHeap::map_bytes`.
pub(super) fn release_map_nodes_chunk(
    root: Option<HamtNodeRef>,
    limit: usize,
    local_account: Option<&ResourceAccount>,
    deferred: &mut Vec<HamtNodeRef>,
) -> u64 {
    let Some(root) = root else {
        return 0;
    };
    if limit == 0 {
        if deferred.try_reserve(1).is_ok() {
            deferred.push(root);
            return 0;
        }
        return release_map_nodes(Some(root), local_account);
    }
    let mut local_refunded = 0u64;
    let mut inline_stack: [Option<HamtNodeRef>; 64] = [const { None }; 64];
    inline_stack[0] = Some(root);
    let mut inline_len = 1usize;
    let mut overflow: Vec<HamtNodeRef> = Vec::new();
    let mut released = 0usize;
    while released < limit {
        let next = if let Some(node) = overflow.pop() {
            Some(node)
        } else if inline_len > 0 {
            inline_len -= 1;
            inline_stack[inline_len].take()
        } else {
            None
        };
        let Some(node) = next else { break };
        released += 1;
        local_refunded += node.try_release_one_refunding(local_account, &mut |child| {
            if inline_len < inline_stack.len() {
                inline_stack[inline_len] = Some(child);
                inline_len += 1;
            } else {
                overflow.push(child);
            }
        });
    }
    let remaining = inline_len + overflow.len();
    if remaining == 0 {
        return local_refunded;
    }
    if deferred.try_reserve(remaining).is_ok() {
        for slot in &mut inline_stack[..inline_len] {
            if let Some(node) = slot.take() {
                deferred.push(node);
            }
        }
        deferred.append(&mut overflow);
        return local_refunded;
    }
    // Native OOM fallback: finish synchronously so bytes are never stranded.
    loop {
        let next = if let Some(node) = overflow.pop() {
            Some(node)
        } else if inline_len > 0 {
            inline_len -= 1;
            inline_stack[inline_len].take()
        } else {
            None
        };
        let Some(node) = next else { break };
        local_refunded += node.try_release_one_refunding(local_account, &mut |child| {
            if inline_len < inline_stack.len() {
                inline_stack[inline_len] = Some(child);
                inline_len += 1;
            } else {
                overflow.push(child);
            }
        });
    }
    local_refunded
}

/// Drains up to `limit` deferred HAMT nodes, returning the total charged bytes
/// freed for `local_account` (each freed node refunds its own physical owner
/// strictly after deallocation).
pub(super) fn drain_map_nodes_chunk(
    deferred: &mut Vec<HamtNodeRef>,
    limit: usize,
    local_account: Option<&ResourceAccount>,
) -> u64 {
    let mut local_refunded = 0u64;
    let mut released = 0usize;
    let mut sync_fallback = 0u64;
    while released < limit {
        let Some(node) = deferred.pop() else {
            break;
        };
        released += 1;
        local_refunded += node.try_release_one_refunding(local_account, &mut |child| {
            if deferred.try_reserve(1).is_ok() {
                deferred.push(child);
            } else {
                sync_fallback += release_map_nodes(Some(child), local_account);
            }
        });
    }
    local_refunded + sync_fallback
}

/// Releases up to `limit` nodes synchronously during a non-suspendable drop or
/// bulk-build rollback, handing any remaining frontier to the active bounded
/// `HamtReaper` (or releasing synchronously when no scheduler reaper is bound).
pub(crate) fn release_nodes_bounded_for_drop(mut stack: Vec<HamtNodeRef>, limit: usize) {
    let mut released = 0usize;
    while released < limit {
        let Some(node) = stack.pop() else {
            return;
        };
        released += 1;
        let _ = node.try_release_one_refunding(None, &mut |child| {
            stack.push(child);
        });
    }
    if stack.is_empty() {
        return;
    }
    if let Err(unhandled) = super::map_reaper::try_enqueue_active_reaper(stack) {
        super::map_reaper::release_frontier_sync(unhandled);
    }
}
