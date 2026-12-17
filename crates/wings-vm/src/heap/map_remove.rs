use std::sync::Arc;

use super::map::{HamtNode, HamtSlot, MapEntry};
use crate::{Reservation, ResourceAccount};

pub(super) enum RemoveOutcome {
    Unchanged,
    RemovedEmpty,
    SingleEntry(MapEntry),
    Updated(Arc<HamtNode>),
}

fn without_index<T: Copy>(items: &[T], pos: usize) -> Vec<T> {
    let mut next = Vec::with_capacity(items.len() - 1);
    next.extend_from_slice(&items[..pos]);
    next.extend_from_slice(&items[pos + 1..]);
    next
}

fn drop_branch_slot(
    bitmap: u16,
    bit: u16,
    children: &[HamtSlot],
    idx: usize,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<RemoveOutcome, u32> {
    if children.len() == 1 {
        return Ok(RemoveOutcome::RemovedEmpty);
    }
    let mut next = Vec::with_capacity(children.len() - 1);
    next.extend_from_slice(&children[..idx]);
    next.extend_from_slice(&children[idx + 1..]);
    if let [HamtSlot::Entry(sole)] = next.as_slice() {
        return Ok(RemoveOutcome::SingleEntry(*sole));
    }
    Ok(RemoveOutcome::Updated(HamtNode::new_branch(
        bitmap & !bit,
        next,
        account,
        charge,
    )?))
}

fn replace_branch_slot(
    bitmap: u16,
    children: &[HamtSlot],
    idx: usize,
    slot: HamtSlot,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<RemoveOutcome, u32> {
    let mut next = children.to_vec();
    next[idx] = slot;
    Ok(RemoveOutcome::Updated(HamtNode::new_branch(
        bitmap, next, account, charge,
    )?))
}

pub(super) fn remove_from_node(
    node: &Arc<HamtNode>,
    hash: u64,
    key: u64,
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
    eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
) -> Result<RemoveOutcome, u32> {
    match node.as_ref() {
        HamtNode::Flat { entries, .. } => {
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
            let built = HamtNode::new_flat(without_index(entries, pos), account, charge)?;
            Ok(RemoveOutcome::Updated(built))
        }
        HamtNode::Branch {
            bitmap, children, ..
        } => {
            let bit = 1u16 << ((hash >> shift) & 0xF);
            if (bitmap & bit) == 0 {
                return Ok(RemoveOutcome::Unchanged);
            }
            let idx = (bitmap & (bit - 1)).count_ones() as usize;
            match &children[idx] {
                HamtSlot::Entry(existing) => {
                    if existing.hash != hash || !eq(existing.key, key)? {
                        return Ok(RemoveOutcome::Unchanged);
                    }
                    drop_branch_slot(*bitmap, bit, children, idx, account, charge)
                }
                HamtSlot::Sub(sub) => {
                    match remove_from_node(sub, hash, key, shift + 4, account, charge, eq)? {
                        RemoveOutcome::Unchanged => Ok(RemoveOutcome::Unchanged),
                        RemoveOutcome::RemovedEmpty => {
                            drop_branch_slot(*bitmap, bit, children, idx, account, charge)
                        }
                        RemoveOutcome::SingleEntry(sole) if children.len() == 1 => {
                            Ok(RemoveOutcome::SingleEntry(sole))
                        }
                        RemoveOutcome::SingleEntry(sole) => replace_branch_slot(
                            *bitmap,
                            children,
                            idx,
                            HamtSlot::Entry(sole),
                            account,
                            charge,
                        ),
                        RemoveOutcome::Updated(new_sub) => replace_branch_slot(
                            *bitmap,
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
        HamtNode::Collision {
            hash: node_hash,
            entries,
            ..
        } => {
            if *node_hash != hash {
                return Ok(RemoveOutcome::Unchanged);
            }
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
            let built =
                HamtNode::new_collision(*node_hash, without_index(entries, pos), account, charge)?;
            Ok(RemoveOutcome::Updated(built))
        }
    }
}

pub(super) fn release_map_nodes(root: Option<Arc<HamtNode>>) -> u64 {
    let Some(root) = root else {
        return 0;
    };
    let mut refunded = 0u64;
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if let Ok(owned) = Arc::try_unwrap(node) {
            match owned {
                HamtNode::Branch {
                    children,
                    charged_bytes,
                    ..
                } => {
                    refunded += u64::from(charged_bytes);
                    for slot in children.into_vec() {
                        if let HamtSlot::Sub(child) = slot {
                            stack.push(child);
                        }
                    }
                }
                HamtNode::Flat { charged_bytes, .. }
                | HamtNode::Collision { charged_bytes, .. } => {
                    refunded += u64::from(charged_bytes);
                }
            }
        }
    }
    refunded
}
