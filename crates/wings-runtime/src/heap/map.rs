use std::alloc::{Layout, alloc, dealloc};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::{Reservation, ResourceAccount};

pub(crate) const MAX_MAP_ENTRIES: usize = 1024;
pub(crate) const MAX_MAP_BYTES: u64 = 65536;
pub(super) const FLAT_MAP_MAX_ENTRIES: usize = 8;
pub(super) const HAMT_WIDTH: usize = 32;

#[inline]
pub(super) fn next_shift(shift: u32) -> u32 {
    if shift == 0 { 4 } else { shift + 5 }
}

#[inline]
pub(super) fn bucket(hash: u64, shift: u32) -> u32 {
    let mask = if shift == 0 { 15 } else { 31 };
    ((hash >> shift) as u32) & mask
}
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
    Sub(HamtNodeRef),
}

impl HamtSlot {
    #[inline]
    pub(super) fn entry_count(&self) -> usize {
        match self {
            Self::Entry(_) => 1,
            Self::Sub(node) => node.len(),
        }
    }

    #[inline]
    pub(super) fn subtree_bytes(&self) -> u32 {
        match self {
            Self::Entry(_) => 0,
            Self::Sub(node) => node.subtree_bytes(),
        }
    }
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NodeKind {
    Flat = 0,
    Branch = 1,
    Collision = 2,
}

/// Single-allocation ref-counted HAMT node header followed immediately in memory
/// by either `payload_len` `MapEntry` items (Flat/Collision) or `payload_len`
/// `HamtSlot` items (Branch).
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
    /// Number of trailing `MapEntry` or `HamtSlot` elements.
    payload_len: u16,
    kind: NodeKind,
}

pub(super) struct HamtNodeRef {
    ptr: NonNull<HamtNodeHeader>,
}

unsafe impl Send for HamtNodeRef {}
unsafe impl Sync for HamtNodeRef {}

impl Clone for HamtNodeRef {
    #[inline]
    fn clone(&self) -> Self {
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
        if unsafe { self.ptr.as_ref() }
            .refs
            .fetch_sub(1, Ordering::Release)
            == 1
        {
            std::sync::atomic::fence(Ordering::Acquire);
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

fn node_layout_slots(len: usize) -> (Layout, usize) {
    let header = Layout::new::<HamtNodeHeader>();
    let array = Layout::array::<HamtSlot>(len).expect("hamt slot layout");
    let (layout, offset) = header.extend(array).expect("hamt node layout");
    (layout.pad_to_align(), offset)
}

impl HamtNodeRef {
    #[inline]
    fn header(&self) -> &HamtNodeHeader {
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

    #[cfg(feature = "transfer-probe")]
    #[inline]
    pub(super) fn charged_bytes(&self) -> u64 {
        u64::from(self.header().charged_bytes)
    }

    #[inline]
    pub(super) fn entries(&self) -> &[MapEntry] {
        let hdr = self.header();
        debug_assert!(matches!(hdr.kind, NodeKind::Flat | NodeKind::Collision));
        let (_, offset) = node_layout_entries(usize::from(hdr.payload_len));
        unsafe {
            let base = self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(offset)
                .cast::<MapEntry>();
            std::slice::from_raw_parts(base, usize::from(hdr.payload_len))
        }
    }

    #[inline]
    pub(super) fn children(&self) -> &[HamtSlot] {
        let hdr = self.header();
        debug_assert!(hdr.kind == NodeKind::Branch);
        let (_, offset) = node_layout_slots(usize::from(hdr.payload_len));
        unsafe {
            let base = self
                .ptr
                .as_ptr()
                .cast::<u8>()
                .add(offset)
                .cast::<HamtSlot>();
            std::slice::from_raw_parts(base, usize::from(hdr.payload_len))
        }
    }

    /// Consumes `self`, decrementing refcount and returning `Some((charged_bytes, children))`
    /// only when this handle was the last strong owner. Used by `release_map_nodes` to
    /// iteratively refund and drop subtrees with zero heap allocation.
    pub(super) fn try_release_one(self, push_child: &mut impl FnMut(HamtNodeRef)) -> u64 {
        let ptr = self.ptr;
        std::mem::forget(self);
        if unsafe { ptr.as_ref() }.refs.fetch_sub(1, Ordering::Release) != 1 {
            return 0;
        }
        std::sync::atomic::fence(Ordering::Acquire);
        unsafe {
            let hdr = ptr.as_ref();
            let charged = u64::from(hdr.charged_bytes);
            let len = usize::from(hdr.payload_len);
            match hdr.kind {
                NodeKind::Branch => {
                    let (layout, offset) = node_layout_slots(len);
                    let base = ptr.as_ptr().cast::<u8>().add(offset).cast::<HamtSlot>();
                    for i in 0..len {
                        let slot = base.add(i).read();
                        if let HamtSlot::Sub(child) = slot {
                            push_child(child);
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
            charged
        }
    }

    /// Iterative drop for regular `Drop` (e.g. rollback on quota failure).
    unsafe fn dealloc_recursive(&mut self) {
        let mut inline_stack: [Option<HamtNodeRef>; 64] = [const { None }; 64];
        let mut inline_len = 0usize;
        let mut overflow_stack: Vec<HamtNodeRef> = Vec::new();
        let ptr = self.ptr;
        let hdr = unsafe { ptr.as_ref() };
        let len = usize::from(hdr.payload_len);
        match hdr.kind {
            NodeKind::Branch => {
                let (layout, offset) = node_layout_slots(len);
                let base = unsafe { ptr.as_ptr().cast::<u8>().add(offset).cast::<HamtSlot>() };
                for i in 0..len {
                    let slot = unsafe { base.add(i).read() };
                    if let HamtSlot::Sub(child) = slot {
                        if inline_len < inline_stack.len() {
                            inline_stack[inline_len] = Some(child);
                            inline_len += 1;
                        } else {
                            overflow_stack.push(child);
                        }
                    }
                }
                unsafe {
                    std::ptr::drop_in_place(ptr.as_ptr());
                    dealloc(ptr.as_ptr().cast::<u8>(), layout);
                }
            }
            NodeKind::Flat | NodeKind::Collision => {
                let (layout, _) = node_layout_entries(len);
                unsafe {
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
        let charged_bytes = layout.size() as u32;
        if u64::from(charged_bytes) > MAX_MAP_BYTES {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        reserve_node_bytes(account, charge, u64::from(charged_bytes))?;
        let raw = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(raw.cast::<HamtNodeHeader>()) else {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        };
        unsafe {
            ptr.as_ptr().write(HamtNodeHeader {
                refs: AtomicUsize::new(1),
                hash,
                bitmap: 0,
                charged_bytes,
                subtree_bytes: charged_bytes,
                count: entries.len() as u16,
                payload_len: entries.len() as u16,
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
        len: usize,
        account: &ResourceAccount,
        charge: &mut Option<Reservation>,
        init: impl FnOnce(&mut [std::mem::MaybeUninit<HamtSlot>]),
    ) -> Result<Self, u32> {
        let (layout, offset) = node_layout_slots(len);
        let charged_bytes = layout.size() as u32;
        reserve_node_bytes(account, charge, u64::from(charged_bytes))?;
        let raw = unsafe { alloc(layout) };
        let Some(ptr) = NonNull::new(raw.cast::<HamtNodeHeader>()) else {
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        };
        let slots_slice = unsafe {
            let dst = raw.add(offset).cast::<std::mem::MaybeUninit<HamtSlot>>();
            let slice = std::slice::from_raw_parts_mut(dst, len);
            init(slice);
            std::slice::from_raw_parts(dst.cast::<HamtSlot>(), len)
        };
        let mut count = 0usize;
        let mut subtree_bytes = charged_bytes;
        #[cfg(feature = "transfer-probe")]
        let (branch_entries, branch_children) = super::map_probe::branch_shape(slots_slice);
        for child in slots_slice {
            count += child.entry_count();
            subtree_bytes = subtree_bytes.saturating_add(child.subtree_bytes());
        }
        if u64::from(subtree_bytes) > MAX_MAP_BYTES {
            unsafe {
                let dst = raw.add(offset).cast::<HamtSlot>();
                for i in 0..len {
                    std::ptr::drop_in_place(dst.add(i));
                }
                dealloc(raw, layout);
            }
            return Err(wings_abi::STATUS_HEAP_EXHAUSTED);
        }
        unsafe {
            ptr.as_ptr().write(HamtNodeHeader {
                refs: AtomicUsize::new(1),
                hash: 0,
                bitmap,
                charged_bytes,
                subtree_bytes,
                count: count as u16,
                payload_len: len as u16,
                kind: NodeKind::Branch,
            });
        }
        #[cfg(feature = "transfer-probe")]
        super::map_probe::record_branch_node_alloc(
            u64::from(charged_bytes),
            branch_entries,
            branch_children,
        );
        Ok(Self { ptr })
    }

    pub(super) fn replace_unique(&mut self, replacement: MapEntry, shift: u32) -> bool {
        let header = self.header();
        if header.refs.load(Ordering::Acquire) != 1 {
            return false;
        }
        let len = usize::from(header.payload_len);
        let base = self.ptr.as_ptr().cast::<u8>();
        let matches_key =
            |entry: &MapEntry| entry.hash == replacement.hash && entry.key == replacement.key;
        let entry = match header.kind {
            NodeKind::Branch => {
                let bit = 1u32 << bucket(replacement.hash, shift);
                if header.bitmap & bit == 0 {
                    return false;
                }
                let index = (header.bitmap & (bit - 1)).count_ones() as usize;
                let (_, offset) = node_layout_slots(len);
                let child = unsafe { &mut *base.add(offset).cast::<HamtSlot>().add(index) };
                match child {
                    HamtSlot::Sub(sub) => {
                        return sub.replace_unique(replacement, next_shift(shift));
                    }
                    HamtSlot::Entry(entry) if matches_key(entry) => entry,
                    _ => return false,
                }
            }
            NodeKind::Flat | NodeKind::Collision => {
                let Some(index) = self.entries().iter().position(matches_key) else {
                    return false;
                };
                let (_, offset) = node_layout_entries(len);
                unsafe { &mut *base.add(offset).cast::<MapEntry>().add(index) }
            }
        };
        entry.value = replacement.value;
        true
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
                let idx = (bitmap & (bit - 1)).count_ones() as usize;
                match &self.children()[idx] {
                    HamtSlot::Entry(entry) => {
                        if entry.hash == hash && eq(entry.key, key)? {
                            Ok(Some(entry.value))
                        } else {
                            Ok(None)
                        }
                    }
                    HamtSlot::Sub(sub) => sub.lookup(hash, key, next_shift(shift), eq),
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
                for child in self.children() {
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
            match current.kind() {
                NodeKind::Branch => {
                    let mut found = None;
                    for slot in current.children() {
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
                                    found = Some(sub);
                                    break;
                                }
                                index -= count;
                            }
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
}

pub(super) use super::map_insert::{insert_into_node, reserve_node_bytes};
pub(super) use super::map_remove::{RemoveOutcome, release_map_nodes, remove_from_node};
