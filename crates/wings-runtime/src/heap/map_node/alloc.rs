use super::*;

impl HamtNodeRef {
    /// Iterative lookup for scalar keys (`u64`), used only by `PartialEq` on
    /// `SharedScalarMap` in tests and assertions.
    pub(crate) fn lookup_scalar(&self, key: u64) -> Option<u64> {
        let hash = crate::heap::map::hash_scalar_key(key);
        let mut node = self;
        let mut shift = 0u32;
        loop {
            match node.kind() {
                NodeKind::Flat | NodeKind::Collision => {
                    return node
                        .entries()
                        .iter()
                        .find(|e| e.key == key)
                        .map(|e| e.value);
                }
                NodeKind::Branch => {
                    let bit = 1u32 << crate::heap::map::bucket(hash, shift);
                    if (node.bitmap() & bit) == 0 {
                        return None;
                    }
                    if (node.entry_bitmap() & bit) != 0 {
                        let idx = (node.entry_bitmap() & (bit - 1)).count_ones() as usize;
                        let entry = node.branch_entries()[idx];
                        return (entry.key == key).then_some(entry.value);
                    }
                    let child_mask = node.bitmap() & !node.entry_bitmap();
                    let idx = (child_mask & (bit - 1)).count_ones() as usize;
                    node = &node.branch_children()[idx];
                    shift = crate::heap::map::next_shift(shift);
                }
            }
        }
    }

    /// Iterative traversal visiting every `(key, value)` pair in this subtree.
    pub(crate) fn visit_all_scalars(&self, visit: &mut impl FnMut(u64, u64) -> bool) -> bool {
        let mut stack: Vec<&HamtNodeRef> = Vec::new();
        stack.push(self);
        while let Some(node) = stack.pop() {
            match node.kind() {
                NodeKind::Flat | NodeKind::Collision => {
                    for e in node.entries() {
                        if !visit(e.key, e.value) {
                            return false;
                        }
                    }
                }
                NodeKind::Branch => {
                    let (entries, children) = node.branch_parts();
                    for e in entries {
                        if !visit(e.key, e.value) {
                            return false;
                        }
                    }
                    for child in children.iter().rev() {
                        stack.push(child);
                    }
                }
            }
        }
        true
    }

    fn alloc_entries(
        kind: NodeKind,
        hash: u64,
        entries: &[MapEntry],
        account: &ResourceAccount,
        new_bytes: &mut u64,
    ) -> Result<Self, u32> {
        let (layout, offset) = node_layout_entries(entries.len());
        if (layout.size() as u64) > MAX_MAP_BYTES || entries.len() > MAX_MAP_ENTRIES {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        let charged_bytes = layout.size() as u32;
        let reservation = account
            .reserve_bytes(u64::from(charged_bytes))
            .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
        // SAFETY: `layout` includes `HamtNodeHeader` (48 B), so size is non-zero.
        let raw = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(raw.cast::<HamtNodeHeader>()) else {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        };
        let _ = reservation.into_raw_bytes();
        *new_bytes = new_bytes.saturating_add(u64::from(charged_bytes));
        // SAFETY: `raw` is freshly allocated for `layout` holding header plus `entries.len()` `MapEntry`s.
        unsafe {
            ptr.as_ptr().write(HamtNodeHeader {
                refs: AtomicUsize::new(1),
                hash,
                bitmap: 0,
                charged_bytes,
                subtree_bytes: charged_bytes,
                count: entries.len() as u32,
                entry_bitmap: 0,
                kind,
                owner: Some(account.clone()),
            });
            let dst = raw.add(offset).cast::<MapEntry>();
            std::ptr::copy_nonoverlapping(entries.as_ptr(), dst, entries.len());
        }
        #[cfg(feature = "transfer-probe")]
        crate::heap::map_probe::record_node_alloc(u64::from(charged_bytes));
        Ok(Self { ptr })
    }

    pub(in crate::heap) fn new_singleton(
        entry: MapEntry,
        account: &ResourceAccount,
        new_bytes: &mut u64,
    ) -> Result<Self, u32> {
        Self::new_flat(&[entry], account, new_bytes)
    }

    pub(in crate::heap) fn new_flat(
        entries: &[MapEntry],
        account: &ResourceAccount,
        new_bytes: &mut u64,
    ) -> Result<Self, u32> {
        Self::alloc_entries(NodeKind::Flat, 0, entries, account, new_bytes)
    }

    pub(in crate::heap) fn new_collision(
        hash: u64,
        entries: &[MapEntry],
        account: &ResourceAccount,
        new_bytes: &mut u64,
    ) -> Result<Self, u32> {
        Self::alloc_entries(NodeKind::Collision, hash, entries, account, new_bytes)
    }

    pub(in crate::heap) fn new_branch_from_init(
        bitmap: u32,
        entry_bitmap: u32,
        entry_count: usize,
        child_count: usize,
        account: &ResourceAccount,
        new_bytes: &mut u64,
        init: impl FnOnce(
            &mut [std::mem::MaybeUninit<MapEntry>],
            &mut [std::mem::MaybeUninit<HamtNodeRef>],
        ),
    ) -> Result<Self, u32> {
        debug_assert_eq!(entry_bitmap & !bitmap, 0);
        debug_assert_eq!(bitmap.count_ones() as usize, entry_count + child_count);
        debug_assert_eq!(entry_bitmap.count_ones() as usize, entry_count);
        let (layout, entry_offset, child_offset) = node_layout_branch(entry_count, child_count);
        let charged_bytes = layout.size() as u32;
        let reservation = account
            .reserve_bytes(u64::from(charged_bytes))
            .map_err(|_| wings_abi::STATUS_HEAP_EXHAUSTED)?;
        // SAFETY: `layout` includes `HamtNodeHeader` (48 B), so size is non-zero.
        let raw = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(raw.cast::<HamtNodeHeader>()) else {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        };
        // SAFETY: `entry_offset`/`child_offset` point to disjoint aligned regions within `raw`.
        unsafe {
            let entries_dst = raw
                .add(entry_offset)
                .cast::<std::mem::MaybeUninit<MapEntry>>();
            let children_dst = raw
                .add(child_offset)
                .cast::<std::mem::MaybeUninit<HamtNodeRef>>();
            init(
                std::slice::from_raw_parts_mut(entries_dst, entry_count),
                std::slice::from_raw_parts_mut(children_dst, child_count),
            );
        }
        // SAFETY: `init` initialized all `child_count` `HamtNodeRef` slots at `child_offset`.
        let children = unsafe {
            std::slice::from_raw_parts(raw.add(child_offset).cast::<HamtNodeRef>(), child_count)
        };
        let mut count = entry_count;
        let mut subtree_bytes = charged_bytes;
        for child in children {
            count += child.len();
            subtree_bytes = subtree_bytes.saturating_add(child.subtree_bytes());
        }
        if u64::from(subtree_bytes) > MAX_MAP_BYTES || count > MAX_MAP_ENTRIES {
            // SAFETY: Dropping initialized children and freeing `raw` with matching `layout`; `MapEntry: Copy`.
            // `reservation` drops automatically and refunds `charged_bytes`.
            unsafe {
                let children_dst = raw.add(child_offset).cast::<HamtNodeRef>();
                for i in 0..child_count {
                    std::ptr::drop_in_place(children_dst.add(i));
                }
                dealloc(raw, layout);
            }
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        let _ = reservation.into_raw_bytes();
        *new_bytes = new_bytes.saturating_add(u64::from(charged_bytes));
        // SAFETY: `ptr` is aligned and exclusively owned; payload arrays were initialized by `init`.
        unsafe {
            ptr.as_ptr().write(HamtNodeHeader {
                refs: AtomicUsize::new(1),
                hash: 0,
                bitmap,
                charged_bytes,
                subtree_bytes,
                count: count as u32,
                entry_bitmap,
                kind: NodeKind::Branch,
                owner: Some(account.clone()),
            });
        }
        #[cfg(feature = "transfer-probe")]
        crate::heap::map_probe::record_branch_node_alloc(
            u64::from(charged_bytes),
            entry_count as u64,
            child_count as u64,
        );
        Ok(Self { ptr })
    }
}
