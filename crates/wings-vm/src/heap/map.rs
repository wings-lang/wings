use std::sync::Arc;

use crate::{Reservation, ResourceAccount, Resources};

pub(crate) const MAX_MAP_ENTRIES: usize = 1024;
pub(crate) const MAX_MAP_BYTES: u64 = 65536;
const FLAT_MAP_MAX_ENTRIES: usize = 8;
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
    Flat {
        entries: Box<[MapEntry]>,
        charged_bytes: u32,
    },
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
            Self::Flat { entries, .. } | Self::Collision { entries, .. } => entries.len(),
            Self::Branch { count, .. } => usize::from(*count),
        }
    }

    #[inline]
    pub(super) fn subtree_bytes(&self) -> u32 {
        match self {
            Self::Flat { charged_bytes, .. } | Self::Collision { charged_bytes, .. } => {
                *charged_bytes
            }
            Self::Branch { subtree_bytes, .. } => *subtree_bytes,
        }
    }

    fn branch_bytes(child_count: usize) -> u32 {
        (std::mem::size_of::<Self>() + child_count * std::mem::size_of::<HamtSlot>()) as u32
    }

    fn entries_bytes(entry_count: usize) -> u32 {
        (std::mem::size_of::<Self>() + entry_count * std::mem::size_of::<MapEntry>()) as u32
    }

    pub(super) fn new_singleton(
        entry: MapEntry,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Arc<Self>, u32> {
        Self::new_flat(vec![entry], account, charge)
    }

    pub(super) fn new_flat(
        entries: Vec<MapEntry>,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Arc<Self>, u32> {
        let charged_bytes = Self::entries_bytes(entries.len());
        if u64::from(charged_bytes) > MAX_MAP_BYTES {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        reserve_node_bytes(account, charge, u64::from(charged_bytes))?;
        Ok(Arc::new(Self::Flat {
            entries: entries.into_boxed_slice(),
            charged_bytes,
        }))
    }

    pub(super) fn new_branch(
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

    pub(super) fn new_collision(
        hash: u64,
        entries: Vec<MapEntry>,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Arc<Self>, u32> {
        let charged_bytes = Self::entries_bytes(entries.len());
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
            Self::Flat { entries, .. } => {
                for entry in entries.iter() {
                    if entry.hash == hash && eq(entry.key, key)? {
                        return Ok(Some(entry.value));
                    }
                }
                Ok(None)
            }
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
            Self::Flat { entries, .. } | Self::Collision { entries, .. } => {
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
                Self::Flat { entries, .. } | Self::Collision { entries, .. } => {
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

fn build_branch_from_entries(
    entries: &[MapEntry],
    shift: u32,
    account: &ResourceAccount,
    charge: &mut Option<Reservation>,
) -> Result<Arc<HamtNode>, u32> {
    if shift >= 64 {
        return HamtNode::new_collision(entries[0].hash, entries.to_vec(), account, charge);
    }
    let mut buckets: [Vec<MapEntry>; 16] = std::array::from_fn(|_| Vec::new());
    for &entry in entries {
        buckets[((entry.hash >> shift) & 0xF) as usize].push(entry);
    }
    let mut bitmap = 0u16;
    let mut children = Vec::new();
    for (nibble, bucket) in buckets.into_iter().enumerate() {
        if bucket.is_empty() {
            continue;
        }
        bitmap |= 1u16 << nibble;
        if bucket.len() == 1 {
            children.push(HamtSlot::Entry(bucket[0]));
        } else {
            let sub = build_branch_from_entries(&bucket, shift + 4, account, charge)?;
            children.push(HamtSlot::Sub(sub));
        }
    }
    HamtNode::new_branch(bitmap, children, account, charge)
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
        HamtNode::Flat { entries, .. } => {
            let mut next = Vec::with_capacity(entries.len() + 1);
            next.extend_from_slice(entries);
            for slot in &mut next {
                if slot.hash == entry.hash && eq(slot.key, entry.key)? {
                    *slot = entry;
                    let built = HamtNode::new_flat(next, account, charge)?;
                    return Ok((built, false));
                }
            }
            next.push(entry);
            let built = if next.len() <= FLAT_MAP_MAX_ENTRIES {
                HamtNode::new_flat(next, account, charge)?
            } else {
                build_branch_from_entries(&next, shift, account, charge)?
            };
            Ok((built, true))
        }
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

pub(super) use super::map_remove::{RemoveOutcome, release_map_nodes, remove_from_node};
