use super::map::{HamtNodeRef, HamtSlot, MapEntry, NodeKind};
use crate::{Reservation, ResourceAccount};

const HAMT_BITS: u32 = 5;
const HAMT_MASK: u64 = (1 << HAMT_BITS) - 1;

pub(super) enum RemoveOutcome {
    Unchanged,
    RemovedEmpty,
    SingleEntry(MapEntry),
    Updated(HamtNodeRef),
}

fn drop_branch_slot(
    bitmap: u32,
    bit: u32,
    children: &[HamtSlot],
    idx: usize,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<RemoveOutcome, u32> {
    if children.len() == 1 {
        return Ok(RemoveOutcome::RemovedEmpty);
    }
    if children.len() == 2 {
        let other = &children[1 - idx];
        if let HamtSlot::Entry(sole) = other {
            return Ok(RemoveOutcome::SingleEntry(*sole));
        }
    }
    let new_len = children.len() - 1;
    let built =
        HamtNodeRef::new_branch_from_init(bitmap & !bit, new_len, account, charge, |dst| {
            for i in 0..idx {
                dst[i].write(children[i].clone());
            }
            for i in idx + 1..children.len() {
                dst[i - 1].write(children[i].clone());
            }
        })?;
    Ok(RemoveOutcome::Updated(built))
}

fn replace_branch_slot(
    bitmap: u32,
    children: &[HamtSlot],
    idx: usize,
    slot: HamtSlot,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<RemoveOutcome, u32> {
    let mut slot = Some(slot);
    let built =
        HamtNodeRef::new_branch_from_init(bitmap, children.len(), account, charge, |dst| {
            for (i, child) in children.iter().enumerate() {
                if i == idx {
                    dst[i].write(slot.take().unwrap());
                } else {
                    dst[i].write(child.clone());
                }
            }
        })?;
    Ok(RemoveOutcome::Updated(built))
}

pub(super) fn remove_from_node(
    node: &HamtNodeRef,
    hash: u64,
    key: u64,
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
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
            let built = HamtNodeRef::new_flat(&buf[..new_len], account, charge)?;
            Ok(RemoveOutcome::Updated(built))
        }
        NodeKind::Branch => {
            let bitmap = node.bitmap();
            let children = node.children();
            let bit = 1u32 << ((hash >> shift) & HAMT_MASK);
            if (bitmap & bit) == 0 {
                return Ok(RemoveOutcome::Unchanged);
            }
            let idx = (bitmap & (bit - 1)).count_ones() as usize;
            match &children[idx] {
                HamtSlot::Entry(existing) => {
                    if existing.hash != hash || !eq(existing.key, key)? {
                        return Ok(RemoveOutcome::Unchanged);
                    }
                    drop_branch_slot(bitmap, bit, children, idx, account, charge)
                }
                HamtSlot::Sub(sub) => {
                    match remove_from_node(sub, hash, key, shift + HAMT_BITS, account, charge, eq)?
                    {
                        RemoveOutcome::Unchanged => Ok(RemoveOutcome::Unchanged),
                        RemoveOutcome::RemovedEmpty => {
                            drop_branch_slot(bitmap, bit, children, idx, account, charge)
                        }
                        RemoveOutcome::SingleEntry(sole) if children.len() == 1 => {
                            Ok(RemoveOutcome::SingleEntry(sole))
                        }
                        RemoveOutcome::SingleEntry(sole) => replace_branch_slot(
                            bitmap,
                            children,
                            idx,
                            HamtSlot::Entry(sole),
                            account,
                            charge,
                        ),
                        RemoveOutcome::Updated(new_sub) => replace_branch_slot(
                            bitmap,
                            children,
                            idx,
                            HamtSlot::Sub(new_sub),
                            account,
                            charge,
                        ),
                    }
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
            let mut next = Vec::with_capacity(entries.len() - 1);
            next.extend_from_slice(&entries[..pos]);
            next.extend_from_slice(&entries[pos + 1..]);
            let built = HamtNodeRef::new_collision(node_hash, &next, account, charge)?;
            Ok(RemoveOutcome::Updated(built))
        }
    }
}

/// Releases unreachable map nodes using a fixed inline stack buffer so dropping
/// a map during GC sweep performs zero heap allocations in the common case.
pub(super) fn release_map_nodes(root: Option<HamtNodeRef>) -> u64 {
    let Some(root) = root else {
        return 0;
    };
    let mut refunded = 0u64;
    let mut inline_stack: [Option<HamtNodeRef>; 64] = [const { None }; 64];
    inline_stack[0] = Some(root);
    let mut inline_len = 1usize;
    let mut overflow: Vec<HamtNodeRef> = Vec::new();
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
        refunded += node.try_release_one(&mut |child| {
            if inline_len < inline_stack.len() {
                inline_stack[inline_len] = Some(child);
                inline_len += 1;
            } else {
                overflow.push(child);
            }
        });
    }
    refunded
}
