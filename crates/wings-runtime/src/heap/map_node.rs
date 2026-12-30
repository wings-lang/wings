mod alloc;

use std::alloc::{Layout, alloc, dealloc};
use std::fmt;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::map::{MAP_RELEASE_CHUNK, MAX_MAP_BYTES, MAX_MAP_ENTRIES, MapEntry, NodeKind};
use crate::ResourceAccount;

/// Single-allocation ref-counted HAMT node header.
///
/// Flat and Collision nodes are followed immediately by `payload_len` `MapEntry`
/// items. Branch nodes store two ascending-bucket arrays in one allocation:
/// `entry_bitmap.count_ones()` `MapEntry` items, then
/// `(bitmap & !entry_bitmap).count_ones()` `HamtNodeRef` items. `bitmap` marks
/// occupied buckets and `entry_bitmap` is the subset holding direct entries.
///
/// Each physical node retains the `ResourceAccount` (`owner`) that funded its
/// `charged_bytes` allocation. Bytes are refunded to `owner` strictly *after*
/// the node's refcount reaches zero and its allocation is freed — never upfront
/// on cross-actor transfer or sender exit.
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
    /// Total entries in this subtree (also the direct entry count for Flat/Collision).
    count: u32,
    /// Branch buckets holding a direct `MapEntry`; zero for Flat/Collision.
    entry_bitmap: u32,
    kind: NodeKind,
    /// Account that funded this physical node's `charged_bytes` quota.
    owner: Option<ResourceAccount>,
}

pub(super) const HAMT_NODE_HEADER_BYTES: usize = std::mem::size_of::<HamtNodeHeader>();
const HEADER_BYTES: usize = HAMT_NODE_HEADER_BYTES;
const ENTRY_BYTES: usize = std::mem::size_of::<MapEntry>();

const _: () = {
    assert!(std::mem::size_of::<HamtNodeHeader>() == 48);
    assert!(std::mem::offset_of!(HamtNodeHeader, entry_bitmap) == 32);
    assert!(std::mem::offset_of!(HamtNodeHeader, kind) == 36);
    assert!(HEADER_BYTES.is_multiple_of(std::mem::align_of::<MapEntry>()));
    assert!(ENTRY_BYTES.is_multiple_of(std::mem::align_of::<HamtNodeRef>()));
};

#[cfg(test)]
pub(super) const ENTRY_BITMAP_OFFSET: usize = std::mem::offset_of!(HamtNodeHeader, entry_bitmap);
#[cfg(test)]
pub(super) const KIND_OFFSET: usize = std::mem::offset_of!(HamtNodeHeader, kind);

pub(crate) struct HamtNodeRef {
    ptr: NonNull<HamtNodeHeader>,
}

impl fmt::Debug for HamtNodeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HamtNodeRef")
            .field("len", &self.len())
            .field("subtree_bytes", &self.subtree_bytes())
            .finish()
    }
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
    pub(crate) fn len(&self) -> usize {
        self.header().count as usize
    }

    #[inline]
    pub(crate) fn subtree_bytes(&self) -> u32 {
        self.header().subtree_bytes
    }

    #[inline]
    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        self.ptr == other.ptr
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn strong_count(&self) -> usize {
        self.header().refs.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn is_owned_by(&self, account: &ResourceAccount) -> bool {
        self.header()
            .owner
            .as_ref()
            .is_some_and(|owner| owner.same(account))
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
        let len = hdr.count as usize;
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
    pub(super) fn raw_addr(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    /// Returns the raw mutable base pointer and count of this node's direct
    /// `MapEntry` payload for exclusive in-place compaction remapping.
    #[inline]
    pub(super) fn entries_raw_mut(&self) -> (*mut MapEntry, usize) {
        let hdr = self.header();
        let len = match hdr.kind {
            NodeKind::Flat | NodeKind::Collision => hdr.count as usize,
            NodeKind::Branch => hdr.entry_bitmap.count_ones() as usize,
        };
        // SAFETY: Direct `MapEntry` items always start at `HEADER_BYTES` with count `len`.
        let base = unsafe {
            self.ptr
                .as_ptr()
                .cast::<u8>()
                .add(HEADER_BYTES)
                .cast::<MapEntry>()
        };
        (base, len)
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
        debug_assert!(index < hdr.count as usize);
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

    /// Deallocates a uniquely owned node (refcount already 0 with Acquire fence),
    /// hands off any Branch children to `push_child`, refunds its `charged_bytes`
    /// to its physical `owner` strictly *after* deallocation, and returns the
    /// bytes refunded to `local_account` (if it matches `owner`).
    unsafe fn dealloc_unique_node(
        ptr: NonNull<HamtNodeHeader>,
        local_account: Option<&ResourceAccount>,
        push_child: &mut impl FnMut(HamtNodeRef),
    ) -> u64 {
        // SAFETY: Caller verified refcount reached zero with Acquire fence; `ptr` is uniquely owned.
        let (charged, owner) = unsafe {
            let hdr_mut = ptr.as_ptr();
            let charged = u64::from((*hdr_mut).charged_bytes);
            let owner = (*hdr_mut).owner.take();
            let layout = match (*hdr_mut).kind {
                NodeKind::Branch => {
                    let entry_count = (*hdr_mut).entry_bitmap.count_ones() as usize;
                    let child_count =
                        ((*hdr_mut).bitmap & !(*hdr_mut).entry_bitmap).count_ones() as usize;
                    let (layout, _, child_offset) = node_layout_branch(entry_count, child_count);
                    let base = ptr
                        .as_ptr()
                        .cast::<u8>()
                        .add(child_offset)
                        .cast::<HamtNodeRef>();
                    for i in 0..child_count {
                        push_child(base.add(i).read());
                    }
                    layout
                }
                NodeKind::Flat | NodeKind::Collision => {
                    node_layout_entries((*hdr_mut).count as usize).0
                }
            };
            std::ptr::drop_in_place(hdr_mut);
            dealloc(ptr.as_ptr().cast::<u8>(), layout);
            (charged, owner)
        };
        if let Some(owner) = owner {
            let is_local = local_account.is_some_and(|local| owner.same(local));
            owner.refund_bytes(charged);
            if is_local { charged } else { 0 }
        } else {
            0
        }
    }

    /// Consumes `self`, decrementing refcount. When this handle was the last
    /// strong owner, deallocates the node, refunds its physical owner strictly
    /// after deallocation, hands any children to `push_child`, and returns the
    /// bytes refunded to `local_account` (if it matches the physical owner).
    pub(super) fn try_release_one_refunding(
        self,
        local_account: Option<&ResourceAccount>,
        push_child: &mut impl FnMut(HamtNodeRef),
    ) -> u64 {
        let ptr = self.ptr;
        std::mem::forget(self);
        // SAFETY: `self` held a strong reference, so `ptr` is live for the decrement.
        if unsafe { ptr.as_ref() }.refs.fetch_sub(1, Ordering::Release) != 1 {
            return 0;
        }
        std::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: Refcount reached zero with Acquire fence; `ptr` is uniquely owned.
        unsafe { Self::dealloc_unique_node(ptr, local_account, push_child) }
    }

    /// Bounded iterative drop for non-suspendable `Drop` (e.g. rollback on
    /// quota/cancel failure or dropping a shared map handle). Releases at most
    /// `MAP_RELEASE_CHUNK` nodes inline and hands any remaining frontier to
    /// the thread's active bounded `HamtReaper` so workers never stall.
    unsafe fn dealloc_recursive(&mut self) {
        let mut inline_stack: [Option<HamtNodeRef>; 64] = [const { None }; 64];
        let mut inline_len = 0usize;
        let mut overflow_stack: Vec<HamtNodeRef> = Vec::new();
        // SAFETY: Caller verified refcount reached zero with Acquire fence; `self.ptr` is uniquely owned.
        let _ = unsafe {
            Self::dealloc_unique_node(self.ptr, None, &mut |child| {
                if inline_len < inline_stack.len() {
                    inline_stack[inline_len] = Some(child);
                    inline_len += 1;
                } else {
                    overflow_stack.push(child);
                }
            })
        };
        let mut released = 1usize;
        while released < MAP_RELEASE_CHUNK {
            let next = if let Some(n) = overflow_stack.pop() {
                Some(n)
            } else if inline_len > 0 {
                inline_len -= 1;
                inline_stack[inline_len].take()
            } else {
                None
            };
            let Some(node) = next else { return };
            released += 1;
            let _ = node.try_release_one_refunding(None, &mut |child| {
                if inline_len < inline_stack.len() {
                    inline_stack[inline_len] = Some(child);
                    inline_len += 1;
                } else {
                    overflow_stack.push(child);
                }
            });
        }
        let remaining_count = inline_len + overflow_stack.len();
        if remaining_count == 0 {
            return;
        }
        let mut remaining = Vec::with_capacity(remaining_count);
        for slot in &mut inline_stack[..inline_len] {
            if let Some(node) = slot.take() {
                remaining.push(node);
            }
        }
        remaining.append(&mut overflow_stack);
        if let Err(unhandled) = super::map_reaper::try_enqueue_active_reaper(remaining) {
            super::map_reaper::release_frontier_sync(unhandled);
        }
    }
}
