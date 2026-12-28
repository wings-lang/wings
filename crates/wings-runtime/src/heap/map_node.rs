use std::alloc::{Layout, alloc, dealloc};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::map::{MAX_MAP_BYTES, MapEntry, NodeKind};
use super::map_insert::reserve_node_bytes;
use crate::{Reservation, ResourceAccount};

/// Single-allocation ref-counted HAMT node header.
///
/// Flat and Collision nodes are followed immediately by `payload_len` `MapEntry`
/// items. Branch nodes store two ascending-bucket arrays in one allocation:
/// `entry_bitmap.count_ones()` `MapEntry` items, then
/// `(bitmap & !entry_bitmap).count_ones()` `HamtNodeRef` items. `bitmap` marks
/// occupied buckets and `entry_bitmap` is the subset holding direct entries.
///
/// The root is copied on every update. Use four bits there, then five bits
/// per level for the remaining 60 bits of the hash.
#[repr(C)]
pub(super) struct HamtNodeHeader {
    refs: AtomicUsize,
    /// `Collision` hash; unused (0) for `Flat` / `Branch`.
    hash: u64,
    /// 32-way branch occupancy bitmap; unused (0) for `Flat` / `Collision`.
    bitmap: u32,
    charged_bytes: u32,
    subtree_bytes: u32,
    /// Total entries in this subtree.
    count: u16,
    /// Occupied buckets for Branch; entry count for Flat/Collision.
    payload_len: u16,
    /// Branch buckets holding a direct `MapEntry`; zero for Flat/Collision.
    entry_bitmap: u32,
    kind: NodeKind,
}

const HEADER_BYTES: usize = std::mem::size_of::<HamtNodeHeader>();
const ENTRY_BYTES: usize = std::mem::size_of::<MapEntry>();

const _: () = {
    assert!(std::mem::size_of::<HamtNodeHeader>() == 40);
    assert!(std::mem::offset_of!(HamtNodeHeader, entry_bitmap) == 32);
    assert!(std::mem::offset_of!(HamtNodeHeader, kind) == 36);
    assert!(HEADER_BYTES.is_multiple_of(std::mem::align_of::<MapEntry>()));
    assert!(ENTRY_BYTES.is_multiple_of(std::mem::align_of::<HamtNodeRef>()));
};

#[cfg(test)]
pub(super) const ENTRY_BITMAP_OFFSET: usize = std::mem::offset_of!(HamtNodeHeader, entry_bitmap);
#[cfg(test)]
pub(super) const KIND_OFFSET: usize = std::mem::offset_of!(HamtNodeHeader, kind);

pub(super) struct HamtNodeRef {
    ptr: NonNull<HamtNodeHeader>,
}

// SAFETY: `HamtNodeRef` uses atomic refcounting and only mutates payload entries
// when `is_unique()` holds with an exclusive `&mut HamtNodeRef`.
unsafe impl Send for HamtNodeRef {}
// SAFETY: Shared `&HamtNodeRef` access is strictly read-only across threads.
unsafe impl Sync for HamtNodeRef {}

impl Clone for HamtNodeRef {
    #[inline]
    fn clone(&self) -> Self {
        // SAFETY: `self.ptr` stays valid while at least one `HamtNodeRef` handle exists.
        let prev = unsafe { self.ptr.as_ref() }
            .refs
            .fetch_add(1, Ordering::Relaxed);
        if prev > isize::MAX as usize {
            std::process::abort();
        }
        Self { ptr: self.ptr }
    }
}

impl Drop for HamtNodeRef {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` is live until this handle drops the final reference count.
        let last = unsafe { self.ptr.as_ref() }
            .refs
            .fetch_sub(1, Ordering::Release)
            == 1;
        if last {
            std::sync::atomic::fence(Ordering::Acquire);
            // SAFETY: Refcount reached zero with Acquire fence; `self` uniquely owns `ptr`.
            unsafe { self.dealloc_recursive() };
        }
    }
}

fn node_layout_entries(len: usize) -> (Layout, usize) {
    let header = Layout::new::<HamtNodeHeader>();
    let array = Layout::array::<MapEntry>(len).expect("hamt entry layout");
    let (layout, offset) = header.extend(array).expect("hamt node layout");
    (layout.pad_to_align(), offset)
}

fn node_layout_branch(entry_count: usize, child_count: usize) -> (Layout, usize, usize) {
    let header = Layout::new::<HamtNodeHeader>();
    let entries = Layout::array::<MapEntry>(entry_count).expect("hamt entry layout");
    let (layout, entry_offset) = header.extend(entries).expect("hamt node layout");
    let children = Layout::array::<HamtNodeRef>(child_count).expect("hamt child layout");
    let (layout, child_offset) = layout.extend(children).expect("hamt node layout");
    (layout.pad_to_align(), entry_offset, child_offset)
}

impl HamtNodeRef {
    #[inline]
    fn header(&self) -> &HamtNodeHeader {
        // SAFETY: `self.ptr` points to an initialized, live `HamtNodeHeader`.
        unsafe { self.ptr.as_ref() }
    }

    #[inline]
    pub(super) fn kind(&self) -> NodeKind {
        self.header().kind
    }

    #[inline]
    pub(super) fn bitmap(&self) -> u32 {
        self.header().bitmap
    }

    #[inline]
    pub(super) fn entry_bitmap(&self) -> u32 {
        self.header().entry_bitmap
    }

    #[inline]
    pub(super) fn collision_hash(&self) -> u64 {
        self.header().hash
    }

    #[inline]
    pub(super) fn len(&self) -> usize {
        usize::from(self.header().count)
    }

    #[inline]
    pub(super) fn subtree_bytes(&self) -> u32 {
        self.header().subtree_bytes
    }

    #[cfg(any(test, feature = "transfer-probe"))]
    #[inline]
    pub(super) fn charged_bytes(&self) -> u64 {
        u64::from(self.header().charged_bytes)
    }

    #[inline]
    pub(super) fn entries(&self) -> &[MapEntry] {
        let hdr = self.header();
        debug_assert!(matches!(hdr.kind, NodeKind::Flat | NodeKind::Collision));
        let len = usize::from(hdr.payload_len);
        debug_assert_eq!(node_layout_entries(len).1, HEADER_BYTES);
        // SAFETY: Flat/Collision nodes store `len` initialized `MapEntry`s immediately after header.
        unsafe {
            let base = self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES)
                .cast::<MapEntry>();
            std::slice::from_raw_parts(base, len)
        }
    }

    #[inline]
    pub(super) fn branch_entries(&self) -> &[MapEntry] {
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        let entry_count = hdr.entry_bitmap.count_ones() as usize;
        // SAFETY: Branch nodes store `entry_count` initialized `MapEntry`s at `HEADER_BYTES`.
        unsafe {
            let base = self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES)
                .cast::<MapEntry>();
            std::slice::from_raw_parts(base, entry_count)
        }
    }

    #[inline]
    pub(super) fn branch_children(&self) -> &[HamtNodeRef] {
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        let entry_count = hdr.entry_bitmap.count_ones() as usize;
        let child_count = (hdr.bitmap & !hdr.entry_bitmap).count_ones() as usize;
        // SAFETY: Branch nodes store `child_count` initialized `HamtNodeRef`s right after `entry_count` entries.
        unsafe {
            let base = self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES + entry_count * ENTRY_BYTES)
                .cast::<HamtNodeRef>();
            std::slice::from_raw_parts(base, child_count)
        }
    }

    #[inline]
    pub(super) fn branch_parts(&self) -> (&[MapEntry], &[HamtNodeRef]) {
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        let entry_count = hdr.entry_bitmap.count_ones() as usize;
        let child_count = (hdr.bitmap & !hdr.entry_bitmap).count_ones() as usize;
        let base = self.ptr.as_ptr().cast::<u8>();
        // SAFETY: Branch allocation holds `entry_count` entries followed by `child_count` children.
        unsafe {
            let entries =
                std::slice::from_raw_parts(base.add(HEADER_BYTES).cast::<MapEntry>(), entry_count);
            let children = std::slice::from_raw_parts(
                base.add(HEADER_BYTES + entry_count * ENTRY_BYTES)
                    .cast::<HamtNodeRef>(),
                child_count,
            );
            (entries, children)
        }
    }

    #[inline]
    pub(super) fn is_unique(&self) -> bool {
        self.header().refs.load(Ordering::Acquire) == 1
    }

    /// # Safety
    /// Caller must have verified `self.is_unique()` and `index < entries.len()`.
    #[inline]
    pub(super) unsafe fn entry_mut(&mut self, index: usize) -> &mut MapEntry {
        debug_assert!(self.is_unique());
        let hdr = self.header();
        debug_assert!(matches!(hdr.kind, NodeKind::Flat | NodeKind::Collision));
        debug_assert!(index < usize::from(hdr.payload_len));
        // SAFETY: Unique refcount + `&mut self` guarantees exclusive access to in-bounds `MapEntry`.
        unsafe {
            &mut *self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES)
                .cast::<MapEntry>()
                .add(index)
        }
    }

    /// # Safety
    /// Caller must have verified `self.is_unique()` and `index < branch_entries.len()`.
    #[inline]
    pub(super) unsafe fn branch_entry_mut(&mut self, index: usize) -> &mut MapEntry {
        debug_assert!(self.is_unique());
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        debug_assert!(index < hdr.entry_bitmap.count_ones() as usize);
        // SAFETY: Unique refcount + `&mut self` guarantees exclusive access to in-bounds branch entry.
        unsafe {
            &mut *self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES)
                .cast::<MapEntry>()
                .add(index)
        }
    }

    /// # Safety
    /// Caller must have verified `self.is_unique()` and `index < branch_children.len()`.
    #[inline]
    pub(super) unsafe fn branch_child_mut(&mut self, index: usize) -> &mut HamtNodeRef {
        debug_assert!(self.is_unique());
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        let entry_count = hdr.entry_bitmap.count_ones() as usize;
        #[cfg(debug_assertions)]
        {
            let child_count = (hdr.bitmap & !hdr.entry_bitmap).count_ones() as usize;
            debug_assert!(index < child_count);
        }
        // SAFETY: Unique refcount + `&mut self` guarantees exclusive access to in-bounds child slot.
        unsafe {
            &mut *self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES + entry_count * ENTRY_BYTES)
                .cast::<HamtNodeRef>()
                .add(index)
        }
    }

    /// Borrows the `idx`-th direct entry of a branch without computing the
    /// sibling array length or materializing a slice.
    #[inline]
    pub(super) fn branch_entry_at(&self, idx: usize) -> &MapEntry {
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        debug_assert!(idx < hdr.entry_bitmap.count_ones() as usize);
        // SAFETY: `idx` is within `entry_bitmap.count_ones()` direct entries at `HEADER_BYTES`.
        unsafe {
            &*self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES)
                .cast::<MapEntry>()
                .add(idx)
        }
    }

    /// Borrows the `idx`-th child reference of a branch. Only the entry count
    /// is needed to locate the child array.
    #[inline]
    pub(super) fn branch_child_at(&self, idx: usize) -> &HamtNodeRef {
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        let entry_count = hdr.entry_bitmap.count_ones() as usize;
        #[cfg(debug_assertions)]
        {
            let child_count = (hdr.bitmap & !hdr.entry_bitmap).count_ones() as usize;
            debug_assert!(idx < child_count);
            let (_, _, child_offset) = node_layout_branch(entry_count, child_count);
            debug_assert_eq!(child_offset, HEADER_BYTES + entry_count * ENTRY_BYTES);
        }
        // SAFETY: `idx` is within the initialized child array right after `entry_count` entries.
        unsafe {
            &*self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES + entry_count * ENTRY_BYTES)
                .cast::<HamtNodeRef>()
                .add(idx)
        }
    }

    /// Consumes `self`, decrementing refcount and returning the node's charge
    /// only when this handle was the last strong owner. Used by
    /// `release_map_nodes` to iteratively refund and drop subtrees with zero
    /// heap allocation.
    pub(super) fn try_release_one(self, push_child: &mut impl FnMut(HamtNodeRef)) -> u64 {
        let ptr = self.ptr;
        std::mem::forget(self);
        // SAFETY: `self` held a strong reference, so `ptr` is live for the decrement.
        if unsafe { ptr.as_ref() }.refs.fetch_sub(1, Ordering::Release) != 1 {
            return 0;
        }
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: Refcount reached zero with Acquire fence; `ptr` is uniquely owned and `MapEntry: Copy`.
        unsafe {
            let hdr = ptr.as_ref();
            let charged = u64::from(hdr.charged_bytes);
            let len = usize::from(hdr.payload_len);
            match hdr.kind {
                NodeKind::Branch => {
                    let entry_count = hdr.entry_bitmap.count_ones() as usize;
                    let child_count = (hdr.bitmap & !hdr.entry_bitmap).count_ones() as usize;
                    let (layout, _, child_offset) = node_layout_branch(entry_count, child_count);
                    let base = ptr
                        .as_ptr()
                        .cast::<u8>()
                        .add(child_offset)
                        .cast::<HamtNodeRef>();
                    for i in 0..child_count {
                        push_child(base.add(i).read());
                    }
                    std::ptr::drop_in_place(ptr.as_ptr());
                    dealloc(ptr.as_ptr().cast::<u8>(), layout);
                }
                NodeKind::Flat | NodeKind::Collision => {
                    let (layout, _) = node_layout_entries(len);
                    std::ptr::drop_in_place(ptr.as_ptr());
                    dealloc(ptr.as_ptr().cast::<u8>(), layout);
                }
            }
            charged
        }
    }

    /// Iterative drop for regular `Drop` (e.g. rollback on quota failure).
    unsafe fn dealloc_recursive(&mut self) {
        let mut inline_stack: [Option<HamtNodeRef>; 64] = [const { None }; 64];
        let mut inline_len = 0usize;
        let mut overflow_stack: Vec<HamtNodeRef> = Vec::new();
        let ptr = self.ptr;
        // SAFETY: Caller verified refcount reached zero with Acquire fence; `ptr` is uniquely owned.
        unsafe {
            let hdr = ptr.as_ref();
            let len = usize::from(hdr.payload_len);
            match hdr.kind {
                NodeKind::Branch => {
                    let entry_count = hdr.entry_bitmap.count_ones() as usize;
                    let child_count = (hdr.bitmap & !hdr.entry_bitmap).count_ones() as usize;
                    let (layout, _, child_offset) = node_layout_branch(entry_count, child_count);
                    let base = ptr
                        .as_ptr()
                        .cast::<u8>()
                        .add(child_offset)
                        .cast::<HamtNodeRef>();
                    for i in 0..child_count {
                        let child = base.add(i).read();
                        if inline_len < inline_stack.len() {
                            inline_stack[inline_len] = Some(child);
                            inline_len += 1;
                        } else {
                            overflow_stack.push(child);
                        }
                    }
                    std::ptr::drop_in_place(ptr.as_ptr());
                    dealloc(ptr.as_ptr().cast::<u8>(), layout);
                }
                NodeKind::Flat | NodeKind::Collision => {
                    let (layout, _) = node_layout_entries(len);
                    std::ptr::drop_in_place(ptr.as_ptr());
                    dealloc(ptr.as_ptr().cast::<u8>(), layout);
                }
            }
        }
        loop {
            let next = if let Some(n) = overflow_stack.pop() {
                Some(n)
            } else if inline_len > 0 {
                inline_len -= 1;
                inline_stack[inline_len].take()
            } else {
                None
            };
            let Some(node) = next else { break };
            let _ = node.try_release_one(&mut |child| {
                if inline_len < inline_stack.len() {
                    inline_stack[inline_len] = Some(child);
                    inline_len += 1;
                } else {
                    overflow_stack.push(child);
                }
            });
        }
    }

    fn alloc_entries(
        kind: NodeKind,
        hash: u64,
        entries: &[MapEntry],
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Self, u32> {
        let (layout, offset) = node_layout_entries(entries.len());
        if (layout.size() as u64) > MAX_MAP_BYTES || entries.len() > usize::from(u16::MAX) {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        let charged_bytes = layout.size() as u32;
        reserve_node_bytes(account, charge, u64::from(charged_bytes))?;
        // SAFETY: `layout` includes `HamtNodeHeader` (40 B), so size is non-zero.
        let raw = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(raw.cast::<HamtNodeHeader>()) else {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        };
        // SAFETY: `raw` is freshly allocated for `layout` holding header plus `entries.len()` `MapEntry`s.
        unsafe {
            ptr.as_ptr().write(HamtNodeHeader {
                refs: AtomicUsize::new(1),
                hash,
                bitmap: 0,
                charged_bytes,
                subtree_bytes: charged_bytes,
                count: entries.len() as u16,
                payload_len: entries.len() as u16,
                entry_bitmap: 0,
                kind,
            });
            let dst = raw.add(offset).cast::<MapEntry>();
            std::ptr::copy_nonoverlapping(entries.as_ptr(), dst, entries.len());
        }
        #[cfg(feature = "transfer-probe")]
        super::map_probe::record_node_alloc(u64::from(charged_bytes));
        Ok(Self { ptr })
    }

    pub(super) fn new_singleton(
        entry: MapEntry,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Self, u32> {
        Self::new_flat(&[entry], account, charge)
    }

    pub(super) fn new_flat(
        entries: &[MapEntry],
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Self, u32> {
        Self::alloc_entries(NodeKind::Flat, 0, entries, account, charge)
    }

    pub(super) fn new_collision(
        hash: u64,
        entries: &[MapEntry],
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
    ) -> Result<Self, u32> {
        Self::alloc_entries(NodeKind::Collision, hash, entries, account, charge)
    }

    pub(super) fn new_branch_from_init(
        bitmap: u32,
        entry_bitmap: u32,
        entry_count: usize,
        child_count: usize,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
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
        reserve_node_bytes(account, charge, u64::from(charged_bytes))?;
        // SAFETY: `layout` includes `HamtNodeHeader` (40 B), so size is non-zero.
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
        if u64::from(subtree_bytes) > MAX_MAP_BYTES || count > usize::from(u16::MAX) {
            // SAFETY: Dropping initialized children and freeing `raw` with matching `layout`; `MapEntry: Copy`.
            unsafe {
                let children_dst = raw.add(child_offset).cast::<HamtNodeRef>();
                for i in 0..child_count {
                    std::ptr::drop_in_place(children_dst.add(i));
                }
                dealloc(raw, layout);
            }
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        // SAFETY: `ptr` is aligned and exclusively owned; payload arrays were initialized by `init`.
        unsafe {
            ptr.as_ptr().write(HamtNodeHeader {
                refs: AtomicUsize::new(1),
                hash: 0,
                bitmap,
                charged_bytes,
                subtree_bytes,
                count: count as u16,
                payload_len: (entry_count + child_count) as u16,
                entry_bitmap,
                kind: NodeKind::Branch,
            });
        }
        #[cfg(feature = "transfer-probe")]
        super::map_probe::record_branch_node_alloc(
            u64::from(charged_bytes),
            entry_count as u64,
            child_count as u64,
        );
        Ok(Self { ptr })
    }
}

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
