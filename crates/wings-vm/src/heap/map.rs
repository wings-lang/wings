use std::sync::Arc;

use crate::{Reservation, ResourceAccount, Resources};

pub(crate) const MAX_MAP_ENTRIES: usize = 1024;
pub(crate) const MAX_MAP_BYTES: u64 = 65536;
pub(crate) const MAP_FLAG_KEY_STR: u8 = 1;
pub(crate) const MAP_FLAG_VAL_REF: u8 = 2;

pub(crate) const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[inline]
pub(crate) fn hash_scalar_key(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
pub(crate) fn fnv1a_update(mut state: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        state ^= u64::from(byte);
        state = state.wrapping_mul(FNV_PRIME);
    }
    state
}

#[inline]
pub(crate) fn fnv1a_finish(state: u64) -> u64 {
    hash_scalar_key(state)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MapEntry {
    pub(crate) hash: u64,
    pub(crate) key: u64,
    pub(crate) value: u64,
}

#[derive(Clone)]
pub(super) enum HamtSlot {
    Entry(MapEntry),
    Sub(Arc<HamtNode>),
}

impl HamtSlot {
    #[inline]
    fn entry_count(&self) -> usize {
        match self {
            Self::Entry(_) => 1,
            Self::Sub(node) => node.len(),
        }
    }

    #[inline]
    fn subtree_bytes(&self) -> u32 {
        match self {
            Self::Entry(_) => 0,
            Self::Sub(node) => node.subtree_bytes(),
        }
    }
}

pub(super) enum HamtNode {
    Branch {
        bitmap: u16,
        children: Box<[HamtSlot]>,
        count: u16,
        charged_bytes: u32,
        subtree_bytes: u32,
    },
    Collision {
        hash: u64,
        entries: Box<[MapEntry]>,
        charged_bytes: u32,
    },
}

impl HamtNode {
    #[inline]
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Branch { count, .. } => usize::from(*count),
            Self::Collision { entries, .. } => entries.len(),
        }
    }

    #[inline]
    pub(super) fn subtree_bytes(&self) -> u32 {
        match self {
            Self::Branch { subtree_bytes, .. } => *subtree_bytes,
            Self::Collision { charged_bytes, .. } => *charged_bytes,
        }
    }

    fn branch_bytes(child_count: usize) -> u32 {
        (std::mem::size_of::<Self>() + child_count * std::mem::size_of::<HamtSlot>()) as u32
    }

    fn collision_bytes(entry_count: usize) -> u32 {
        (std::mem::size_of::<Self>() + entry_count * std::mem::size_of::<MapEntry>()) as u32
    }

    pub(super) fn new_singleton(
        entry: MapEntry,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Arc<Self>, u32> {
        let bit = 1u16 << (entry.hash & 0xF);
        Self::new_branch(bit, vec![HamtSlot::Entry(entry)], account, charge)
    }

    fn new_branch(
        bitmap: u16,
        children: Vec<HamtSlot>,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Arc<Self>, u32> {
        let charged_bytes = Self::branch_bytes(children.len());
        reserve_node_bytes(account, charge, u64::from(charged_bytes))?;
        let mut count = 0usize;
        let mut subtree_bytes = charged_bytes;
        for child in &children {
            count += child.entry_count();
            subtree_bytes = subtree_bytes.saturating_add(child.subtree_bytes());
        }
        if u64::from(subtree_bytes) > MAX_MAP_BYTES {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        Ok(Arc::new(Self::Branch {
            bitmap,
            children: children.into_boxed_slice(),
            count: count as u16,
            charged_bytes,
            subtree_bytes,
        }))
    }

    fn new_collision(
        hash: u64,
        entries: Vec<MapEntry>,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Arc<Self>, u32> {
        let charged_bytes = Self::collision_bytes(entries.len());
        if u64::from(charged_bytes) > MAX_MAP_BYTES {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        reserve_node_bytes(account, charge, u64::from(charged_bytes))?;
        Ok(Arc::new(Self::Collision {
            hash,
            entries: entries.into_boxed_slice(),
            charged_bytes,
        }))
    }

    pub(crate) fn lookup(
        &self,
        hash: u64,
        key: u64,
        shift: u32,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Option<u64>, u32> {
        match self {
            Self::Branch {
                bitmap, children, ..
            } => {
                let bit = 1u16 << ((hash >> shift) & 0xF);
                if (bitmap & bit) == 0 {
                    return Ok(None);
                }
                let idx = (bitmap & (bit - 1)).count_ones() as usize;
                match &children[idx] {
                    HamtSlot::Entry(entry) => {
                        if entry.hash == hash && eq(entry.key, key)? {
                            Ok(Some(entry.value))
                        } else {
                            Ok(None)
                        }
                    }
                    HamtSlot::Sub(sub) => sub.lookup(hash, key, shift + 4, eq),
                }
            }
            Self::Collision {
                hash: node_hash,
                entries,
                ..
            } => {
                if *node_hash != hash {
                    return Ok(None);
                }
                for entry in entries.iter() {
                    if eq(entry.key, key)? {
                        return Ok(Some(entry.value));
                    }
                }
                Ok(None)
            }
        }
    }

    pub(super) fn visit_window(
        &self,
        mut start: usize,
        mut count: usize,
        visit: &mut impl FnMut(&MapEntry),
    ) {
        match self {
            Self::Collision { entries, .. } => {
                entries.iter().skip(start).take(count).for_each(visit);
            }
            Self::Branch { children, .. } => {
                for child in children {
                    if count == 0 {
                        break;
                    }
                    let len = child.entry_count();
                    if start >= len {
                        start -= len;
                        continue;
                    }
                    let take = count.min(len - start);
                    match child {
                        HamtSlot::Entry(entry) => visit(entry),
                        HamtSlot::Sub(node) => node.visit_window(start, take, visit),
                    }
                    count -= take;
                    start = 0;
                }
            }
        }
    }

    pub(crate) fn entry_at(&self, mut index: usize) -> Option<MapEntry> {
        let mut current = self;
        loop {
            match current {
                Self::Branch { children, .. } => {
                    let mut found = None;
                    for slot in children.iter() {
                        match slot {
                            HamtSlot::Entry(entry) => {
                                if index == 0 {
                                    return Some(*entry);
                                }
                                index -= 1;
                            }
                            HamtSlot::Sub(sub) => {
                                let count = sub.len();
                                if index < count {
                                    found = Some(sub.as_ref());
                                    break;
                                }
                                index -= count;
                            }
                        }
                    }
                    current = found?;
                }
                Self::Collision { entries, .. } => {
                    return entries.get(index).copied();
                }
            }
        }
    }
}

fn reserve_node_bytes(
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
    bytes: u64,
) -> Result<(), u32> {
    let res = account
        .reserve(Resources {
            bytes,
            ..Resources::default()
        })
        .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
    match charge {
        Some(existing) => existing.merge(res),
        None => *charge = Some(res),
    }
    Ok(())
}

fn merge_two_entries(
    first: MapEntry,
    second: MapEntry,
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<Arc<HamtNode>, u32> {
    if shift >= 64 {
        return HamtNode::new_collision(first.hash, vec![first, second], account, charge);
    }
    let b1 = ((first.hash >> shift) & 0xF) as u32;
    let b2 = ((second.hash >> shift) & 0xF) as u32;
    if b1 == b2 {
        let sub = merge_two_entries(first, second, shift + 4, account, charge)?;
        HamtNode::new_branch(1u16 << b1, vec![HamtSlot::Sub(sub)], account, charge)
    } else if b1 < b2 {
        HamtNode::new_branch(
            (1u16 << b1) | (1u16 << b2),
            vec![HamtSlot::Entry(first), HamtSlot::Entry(second)],
            account,
            charge,
        )
    } else {
        HamtNode::new_branch(
            (1u16 << b1) | (1u16 << b2),
            vec![HamtSlot::Entry(second), HamtSlot::Entry(first)],
            account,
            charge,
        )
    }
}

pub(super) fn insert_into_node(
    node: &Arc<HamtNode>,
    entry: MapEntry,
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
    eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
) -> Result<(Arc<HamtNode>, bool), u32> {
    match node.as_ref() {
        HamtNode::Branch {
            bitmap, children, ..
        } => {
            let bit = 1u16 << ((entry.hash >> shift) & 0xF);
            let idx = (bitmap & (bit - 1)).count_ones() as usize;
            if (bitmap & bit) == 0 {
                let mut next = Vec::with_capacity(children.len() + 1);
                next.extend_from_slice(&children[..idx]);
                next.push(HamtSlot::Entry(entry));
                next.extend_from_slice(&children[idx..]);
                let built = HamtNode::new_branch(bitmap | bit, next, account, charge)?;
                return Ok((built, true));
            }
            let (replacement, added) = match &children[idx] {
                HamtSlot::Entry(existing) => {
                    if existing.hash == entry.hash && eq(existing.key, entry.key)? {
                        (HamtSlot::Entry(entry), false)
                    } else {
                        let sub = merge_two_entries(*existing, entry, shift + 4, account, charge)?;
                        (HamtSlot::Sub(sub), true)
                    }
                }
                HamtSlot::Sub(sub) => {
                    let (new_sub, added) =
                        insert_into_node(sub, entry, shift + 4, account, charge, eq)?;
                    (HamtSlot::Sub(new_sub), added)
                }
            };
            let mut next = children.to_vec();
            next[idx] = replacement;
            let built = HamtNode::new_branch(*bitmap, next, account, charge)?;
            Ok((built, added))
        }
        HamtNode::Collision {
            hash: node_hash,
            entries,
            ..
        } => {
            if *node_hash != entry.hash {
                return Err(wings_abi::STATUS_INVALID_ROOT);
            }
            let mut next = entries.to_vec();
            for slot in &mut next {
                if eq(slot.key, entry.key)? {
                    *slot = entry;
                    let built = HamtNode::new_collision(*node_hash, next, account, charge)?;
                    return Ok((built, false));
                }
            }
            next.push(entry);
            let built = HamtNode::new_collision(*node_hash, next, account, charge)?;
            Ok((built, true))
        }
    }
}

pub(super) enum RemoveOutcome {
    Unchanged,
    RemovedEmpty,
    SingleEntry(MapEntry),
    Updated(Arc<HamtNode>),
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
                    if children.len() == 1 {
                        return Ok(RemoveOutcome::RemovedEmpty);
                    }
                    let mut next = Vec::with_capacity(children.len() - 1);
                    next.extend_from_slice(&children[..idx]);
                    next.extend_from_slice(&children[idx + 1..]);
                    if next.len() == 1 {
                        if let HamtSlot::Entry(sole) = next[0] {
                            return Ok(RemoveOutcome::SingleEntry(sole));
                        }
                    }
                    let built = HamtNode::new_branch(bitmap & !bit, next, account, charge)?;
                    Ok(RemoveOutcome::Updated(built))
                }
                HamtSlot::Sub(sub) => {
                    match remove_from_node(sub, hash, key, shift + 4, account, charge, eq)? {
                        RemoveOutcome::Unchanged => Ok(RemoveOutcome::Unchanged),
                        RemoveOutcome::RemovedEmpty => {
                            if children.len() == 1 {
                                return Ok(RemoveOutcome::RemovedEmpty);
                            }
                            let mut next = Vec::with_capacity(children.len() - 1);
                            next.extend_from_slice(&children[..idx]);
                            next.extend_from_slice(&children[idx + 1..]);
                            if next.len() == 1 {
                                if let HamtSlot::Entry(sole) = next[0] {
                                    return Ok(RemoveOutcome::SingleEntry(sole));
                                }
                            }
                            let built = HamtNode::new_branch(bitmap & !bit, next, account, charge)?;
                            Ok(RemoveOutcome::Updated(built))
                        }
                        RemoveOutcome::SingleEntry(sole) => {
                            if children.len() == 1 {
                                return Ok(RemoveOutcome::SingleEntry(sole));
                            }
                            let mut next = children.to_vec();
                            next[idx] = HamtSlot::Entry(sole);
                            let built = HamtNode::new_branch(*bitmap, next, account, charge)?;
                            Ok(RemoveOutcome::Updated(built))
                        }
                        RemoveOutcome::Updated(new_sub) => {
                            let mut next = children.to_vec();
                            next[idx] = HamtSlot::Sub(new_sub);
                            let built = HamtNode::new_branch(*bitmap, next, account, charge)?;
                            Ok(RemoveOutcome::Updated(built))
                        }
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
                let sole = entries[1 - pos];
                return Ok(RemoveOutcome::SingleEntry(sole));
            }
            let mut next = Vec::with_capacity(entries.len() - 1);
            next.extend_from_slice(&entries[..pos]);
            next.extend_from_slice(&entries[pos + 1..]);
            let built = HamtNode::new_collision(*node_hash, next, account, charge)?;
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
                HamtNode::Collision { charged_bytes, .. } => {
                    refunded += u64::from(charged_bytes);
                }
            }
        }
    }
    refunded
}
