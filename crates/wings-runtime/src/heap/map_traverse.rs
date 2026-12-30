use super::map::{
    MAP_FLAG_ALL_BOOL_VALUES, MAP_RELEASE_CHUNK, MAX_MAP_ENTRIES, MapEntry, NodeKind,
    RemoveOutcome, bucket, build_hamt_bulk, insert_into_node, next_shift,
    release_nodes_bounded_for_drop, remove_from_node,
};
use super::map_insert::replace_shared_path;
use super::map_node::HamtNodeRef;
use super::map_storage::{PreparedMap, StoredMap};
use crate::ResourceAccount;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InplaceReplace {
    Full,
    Partial {
        reused_ancestors: u32,
        copied_nodes: u32,
    },
    PartialFallback {
        shared_depth: u32,
    },
    MissingKey,
    Shared(u32),
}

impl PreparedMap {
    pub(crate) fn from_insert(
        base: &StoredMap,
        entry: MapEntry,
        account: &ResourceAccount,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Self, u32> {
        let mut new_node_bytes = 0u64;
        let next_flags = if entry.value <= 1 {
            base.flags
        } else {
            base.flags & !MAP_FLAG_ALL_BOOL_VALUES
        };
        match &base.root {
            None => {
                let root = HamtNodeRef::new_singleton(entry, account, &mut new_node_bytes)?;
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(root.charged_bytes());
                Ok(Self {
                    map: StoredMap {
                        root: Some(root),
                        flags: next_flags,
                        len: 1,
                    },
                    new_node_bytes,
                })
            }
            Some(root) => {
                let (new_root, added) =
                    insert_into_node(root, entry, 0, account, &mut new_node_bytes, eq)?;
                let new_len = (base.len as usize) + usize::from(added);
                if new_len > MAX_MAP_ENTRIES {
                    return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
                }
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(new_root.charged_bytes());
                Ok(Self {
                    map: StoredMap {
                        root: Some(new_root),
                        flags: next_flags,
                        len: new_len as u32,
                    },
                    new_node_bytes,
                })
            }
        }
    }

    pub(crate) fn from_remove(
        base: &StoredMap,
        hash: u64,
        key: u64,
        account: &ResourceAccount,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Self, u32> {
        let Some(root) = &base.root else {
            return Ok(Self {
                map: StoredMap::empty(base.ref_flags()),
                new_node_bytes: 0,
            });
        };
        let mut new_node_bytes = 0u64;
        match remove_from_node(root, hash, key, 0, account, &mut new_node_bytes, eq)? {
            RemoveOutcome::Unchanged => Ok(Self {
                map: StoredMap {
                    root: Some(root.clone()),
                    flags: base.flags,
                    len: base.len,
                },
                new_node_bytes: 0,
            }),
            RemoveOutcome::RemovedEmpty => Ok(Self {
                map: StoredMap::empty(base.ref_flags()),
                new_node_bytes: 0,
            }),
            RemoveOutcome::SingleEntry(sole) => {
                let new_root = HamtNodeRef::new_singleton(sole, account, &mut new_node_bytes)?;
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(new_root.charged_bytes());
                let flags = if !base.key_is_str() && !base.val_is_ref() && sole.value <= 1 {
                    base.ref_flags() | MAP_FLAG_ALL_BOOL_VALUES
                } else {
                    base.flags
                };
                Ok(Self {
                    map: StoredMap {
                        root: Some(new_root),
                        flags,
                        len: 1,
                    },
                    new_node_bytes,
                })
            }
            RemoveOutcome::Updated(new_root) => {
                #[cfg(feature = "transfer-probe")]
                super::map_probe::record_root_rebuild(new_root.charged_bytes());
                Ok(Self {
                    map: StoredMap {
                        root: Some(new_root),
                        flags: base.flags,
                        len: base.len - 1,
                    },
                    new_node_bytes,
                })
            }
        }
    }

    pub(crate) fn from_bulk_entries(
        flags: u8,
        entries: &mut [MapEntry],
        account: &ResourceAccount,
        checkpoint: &mut dyn FnMut() -> Result<(), u32>,
    ) -> Result<Self, u32> {
        if entries.is_empty() {
            return Ok(Self::empty(flags));
        }
        if entries.len() > MAX_MAP_ENTRIES {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        let all_bool = (flags & (super::map::MAP_FLAG_KEY_STR | super::map::MAP_FLAG_VAL_REF)) == 0
            && entries.iter().all(|e| e.value <= 1);
        let stored_flags = if all_bool {
            flags | MAP_FLAG_ALL_BOOL_VALUES
        } else {
            flags & !MAP_FLAG_ALL_BOOL_VALUES
        };
        let mut new_node_bytes = 0u64;
        let mut rollback_roots = Vec::new();
        match build_hamt_bulk(
            entries,
            0,
            account,
            &mut new_node_bytes,
            &mut rollback_roots,
            checkpoint,
        ) {
            Ok(root) => Ok(Self {
                map: StoredMap {
                    root: Some(root),
                    flags: stored_flags,
                    len: entries.len() as u32,
                },
                new_node_bytes,
            }),
            Err(status) => {
                if !rollback_roots.is_empty() {
                    release_nodes_bounded_for_drop(rollback_roots, MAP_RELEASE_CHUNK);
                }
                Err(status)
            }
        }
    }
}

impl StoredMap {
    #[inline]
    pub(crate) fn visit_all(&self, visit: &mut impl FnMut(&MapEntry)) {
        if let Some(root) = &self.root {
            root.visit_all(visit);
        }
    }

    #[inline]
    pub(crate) fn try_visit_all(
        &self,
        visit: &mut impl FnMut(&MapEntry) -> Result<(), u32>,
    ) -> Result<(), u32> {
        if let Some(root) = &self.root {
            root.try_visit_all(visit)?;
        }
        Ok(())
    }

    /// Rewrites `HeapRef` keys and/or values across this map's HAMT nodes in
    /// place while skipping nodes already remapped via another persistent
    /// snapshot in `visited`.
    ///
    /// # Safety
    /// Caller must hold exclusive `&mut RecordHeap` access so no aliased
    /// references to any shared `HamtNodeHeader` exist.
    pub(super) unsafe fn remap_refs_exclusive(
        &self,
        visited: &mut Option<std::collections::HashSet<usize>>,
        remap: &mut impl FnMut(u64) -> Option<u64>,
    ) {
        let key_is_str = self.key_is_str();
        let val_is_ref = self.val_is_ref();
        if (!key_is_str && !val_is_ref) || self.len == 0 {
            return;
        }
        if let Some(root) = &self.root {
            // SAFETY: Caller guarantees exclusive `&mut RecordHeap` ownership.
            unsafe { root.remap_refs_exclusive(key_is_str, val_is_ref, visited, remap) };
        }
    }
}

impl HamtNodeRef {
    /// # Safety
    /// Caller must hold exclusive `&mut RecordHeap` access over every
    /// `StoredMap` sharing nodes in this subtree.
    pub(super) unsafe fn remap_refs_exclusive(
        &self,
        key_is_str: bool,
        val_is_ref: bool,
        visited: &mut Option<std::collections::HashSet<usize>>,
        remap: &mut impl FnMut(u64) -> Option<u64>,
    ) {
        if let Some(seen) = visited.as_mut()
            && !seen.insert(self.raw_addr())
        {
            return;
        }
        let (base, len) = self.entries_raw_mut();
        for idx in 0..len {
            // SAFETY: Exclusive `&mut RecordHeap` guarantees no aliased reads or
            // writes to `HamtNodeHeader` payload entries exist while remapping.
            unsafe {
                let entry = &mut *base.add(idx);
                if key_is_str && let Some(new_key) = remap(entry.key) {
                    entry.key = new_key;
                }
                if val_is_ref && let Some(new_val) = remap(entry.value) {
                    entry.value = new_val;
                }
            }
        }
        if self.kind() == NodeKind::Branch {
            for child in self.branch_children() {
                // SAFETY: Same exclusive `&mut RecordHeap` invariant holds for every child.
                unsafe { child.remap_refs_exclusive(key_is_str, val_is_ref, visited, remap) };
            }
        }
    }
    pub(crate) fn lookup(
        &self,
        hash: u64,
        key: u64,
        shift: u32,
        eq: &mut dyn FnMut(u64, u64) -> Result<bool, u32>,
    ) -> Result<Option<u64>, u32> {
        match self.kind() {
            NodeKind::Flat => {
                for entry in self.entries() {
                    if entry.hash == hash && eq(entry.key, key)? {
                        return Ok(Some(entry.value));
                    }
                }
                Ok(None)
            }
            NodeKind::Branch => {
                let bit = 1u32 << bucket(hash, shift);
                let bitmap = self.bitmap();
                if (bitmap & bit) == 0 {
                    return Ok(None);
                }
                let entry_bitmap = self.entry_bitmap();
                if entry_bitmap & bit != 0 {
                    let idx = (entry_bitmap & (bit - 1)).count_ones() as usize;
                    let entry = self.branch_entry_at(idx);
                    if entry.hash == hash && eq(entry.key, key)? {
                        Ok(Some(entry.value))
                    } else {
                        Ok(None)
                    }
                } else {
                    let child_bitmap = bitmap & !entry_bitmap;
                    let idx = (child_bitmap & (bit - 1)).count_ones() as usize;
                    self.branch_child_at(idx)
                        .lookup(hash, key, next_shift(shift), eq)
                }
            }
            NodeKind::Collision => {
                if self.collision_hash() != hash {
                    return Ok(None);
                }
                for entry in self.entries() {
                    if eq(entry.key, key)? {
                        return Ok(Some(entry.value));
                    }
                }
                Ok(None)
            }
        }
    }

    /// Visits every entry in the subtree in canonical traversal order without
    /// restarting from the root per window.
    pub(crate) fn visit_all(&self, visit: &mut impl FnMut(&MapEntry)) {
        match self.kind() {
            NodeKind::Flat | NodeKind::Collision => {
                self.entries().iter().for_each(visit);
            }
            NodeKind::Branch => {
                let entry_bitmap = self.entry_bitmap();
                let mut remaining = self.bitmap();
                let (entries, children) = self.branch_parts();
                let mut entry_idx = 0usize;
                let mut child_idx = 0usize;
                while remaining != 0 {
                    let bit = 1u32 << remaining.trailing_zeros();
                    remaining &= remaining - 1;
                    if entry_bitmap & bit != 0 {
                        visit(&entries[entry_idx]);
                        entry_idx += 1;
                    } else {
                        children[child_idx].visit_all(visit);
                        child_idx += 1;
                    }
                }
            }
        }
    }

    /// Fallible variant of `visit_all` so callers can run preemption/cancel
    /// checkpoints in chunks while streaming large maps without extra copies.
    pub(crate) fn try_visit_all(
        &self,
        visit: &mut impl FnMut(&MapEntry) -> Result<(), u32>,
    ) -> Result<(), u32> {
        match self.kind() {
            NodeKind::Flat | NodeKind::Collision => {
                for entry in self.entries() {
                    visit(entry)?;
                }
            }
            NodeKind::Branch => {
                let entry_bitmap = self.entry_bitmap();
                let mut remaining = self.bitmap();
                let (entries, children) = self.branch_parts();
                let mut entry_idx = 0usize;
                let mut child_idx = 0usize;
                while remaining != 0 {
                    let bit = 1u32 << remaining.trailing_zeros();
                    remaining &= remaining - 1;
                    if entry_bitmap & bit != 0 {
                        visit(&entries[entry_idx])?;
                        entry_idx += 1;
                    } else {
                        children[child_idx].try_visit_all(visit)?;
                        child_idx += 1;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn visit_window(
        &self,
        mut start: usize,
        mut count: usize,
        visit: &mut impl FnMut(&MapEntry),
    ) {
        match self.kind() {
            NodeKind::Flat | NodeKind::Collision => {
                self.entries()
                    .iter()
                    .skip(start)
                    .take(count)
                    .for_each(visit);
            }
            NodeKind::Branch => {
                let entry_bitmap = self.entry_bitmap();
                let mut remaining = self.bitmap();
                let (entries, children) = self.branch_parts();
                let mut entry_idx = 0usize;
                let mut child_idx = 0usize;
                while remaining != 0 && count != 0 {
                    let bit = 1u32 << remaining.trailing_zeros();
                    remaining &= remaining - 1;
                    if entry_bitmap & bit != 0 {
                        let entry = &entries[entry_idx];
                        entry_idx += 1;
                        if start >= 1 {
                            start -= 1;
                            continue;
                        }
                        visit(entry);
                        count -= 1;
                        start = 0;
                    } else {
                        let node = &children[child_idx];
                        child_idx += 1;
                        let len = node.len();
                        if start >= len {
                            start -= len;
                            continue;
                        }
                        let take = count.min(len - start);
                        node.visit_window(start, take, visit);
                        count -= take;
                        start = 0;
                    }
                }
            }
        }
    }

    pub(crate) fn entry_at(&self, mut index: usize) -> Option<MapEntry> {
        let mut current = self;
        loop {
            match current.kind() {
                NodeKind::Branch => {
                    let entry_bitmap = current.entry_bitmap();
                    let mut remaining = current.bitmap();
                    let (entries, children) = current.branch_parts();
                    let mut entry_idx = 0usize;
                    let mut child_idx = 0usize;
                    let mut found = None;
                    while remaining != 0 {
                        let bit = 1u32 << remaining.trailing_zeros();
                        remaining &= remaining - 1;
                        if entry_bitmap & bit != 0 {
                            if index == 0 {
                                return Some(entries[entry_idx]);
                            }
                            index -= 1;
                            entry_idx += 1;
                        } else {
                            let sub = &children[child_idx];
                            child_idx += 1;
                            let count = sub.len();
                            if index < count {
                                found = Some(sub);
                                break;
                            }
                            index -= count;
                        }
                    }
                    current = found?;
                }
                NodeKind::Flat | NodeKind::Collision => {
                    return current.entries().get(index).copied();
                }
            }
        }
    }

    #[inline]
    pub(super) fn replace_unique_outcome(
        &mut self,
        replacement: MapEntry,
        shift: u32,
        account: &ResourceAccount,
        new_bytes: &mut u64,
        eq: &mut impl FnMut(u64, u64) -> bool,
    ) -> InplaceReplace {
        if !self.is_unique() || !self.is_owned_by(account) {
            return InplaceReplace::Shared(0);
        }
        self.replace_exclusive_at(replacement, shift, 0, account, new_bytes, eq)
    }

    fn replace_exclusive_at(
        &mut self,
        replacement: MapEntry,
        shift: u32,
        depth: u32,
        account: &ResourceAccount,
        new_bytes: &mut u64,
        eq: &mut impl FnMut(u64, u64) -> bool,
    ) -> InplaceReplace {
        debug_assert!(self.is_unique());
        match self.kind() {
            NodeKind::Branch => {
                let bit = 1u32 << bucket(replacement.hash, shift);
                let bitmap = self.bitmap();
                if bitmap & bit == 0 {
                    return InplaceReplace::MissingKey;
                }
                let entry_bitmap = self.entry_bitmap();
                if entry_bitmap & bit != 0 {
                    let index = (entry_bitmap & (bit - 1)).count_ones() as usize;
                    // SAFETY: `replace_exclusive_at` precondition guarantees `self.is_unique()` and `bit` is set.
                    let entry = unsafe { self.branch_entry_mut(index) };
                    if entry.hash != replacement.hash || !eq(entry.key, replacement.key) {
                        return InplaceReplace::MissingKey;
                    }
                    entry.value = replacement.value;
                    return InplaceReplace::Full;
                }
                let child_bitmap = bitmap & !entry_bitmap;
                let index = (child_bitmap & (bit - 1)).count_ones() as usize;
                // SAFETY: `replace_exclusive_at` precondition guarantees `self.is_unique()` and `bit` is a child.
                let child = unsafe { self.branch_child_mut(index) };
                if child.is_unique() && child.is_owned_by(account) {
                    return match child.replace_exclusive_at(
                        replacement,
                        next_shift(shift),
                        depth + 1,
                        account,
                        new_bytes,
                        eq,
                    ) {
                        InplaceReplace::Full => InplaceReplace::Full,
                        InplaceReplace::Partial {
                            reused_ancestors,
                            copied_nodes,
                        } => InplaceReplace::Partial {
                            reused_ancestors: reused_ancestors + 1,
                            copied_nodes,
                        },
                        InplaceReplace::PartialFallback { shared_depth } => {
                            InplaceReplace::PartialFallback { shared_depth }
                        }
                        InplaceReplace::MissingKey => InplaceReplace::MissingKey,
                        InplaceReplace::Shared(_) => InplaceReplace::PartialFallback {
                            shared_depth: depth + 1,
                        },
                    };
                }
                match replace_shared_path(
                    child,
                    replacement,
                    next_shift(shift),
                    account,
                    new_bytes,
                    eq,
                ) {
                    Ok(None) => InplaceReplace::MissingKey,
                    Ok(Some((new_child, copied_nodes))) => {
                        debug_assert_eq!(
                            child.len(),
                            new_child.len(),
                            "replacement must keep the same subtree size"
                        );
                        debug_assert_eq!(
                            child.subtree_bytes(),
                            new_child.subtree_bytes(),
                            "replacement must keep the same subtree bytes"
                        );
                        *child = new_child;
                        InplaceReplace::Partial {
                            reused_ancestors: 1,
                            copied_nodes,
                        }
                    }
                    Err(_) => InplaceReplace::PartialFallback {
                        shared_depth: depth + 1,
                    },
                }
            }
            NodeKind::Flat | NodeKind::Collision => {
                let index = {
                    let entries = self.entries();
                    let Some(index) = entries.iter().position(|entry| {
                        entry.hash == replacement.hash && eq(entry.key, replacement.key)
                    }) else {
                        return InplaceReplace::MissingKey;
                    };
                    index
                };
                // SAFETY: `replace_exclusive_at` precondition guarantees `self.is_unique()` and `index` is in bounds.
                unsafe { self.entry_mut(index) }.value = replacement.value;
                InplaceReplace::Full
            }
        }
    }
}
