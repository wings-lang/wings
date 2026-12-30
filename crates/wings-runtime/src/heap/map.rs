pub(crate) const MAX_MAP_ENTRIES: usize = 65_536;
pub(crate) const MAX_MAP_BYTES: u64 = 8 << 20;
pub(super) const FLAT_MAP_MAX_ENTRIES: usize = 8;
pub(super) const HAMT_WIDTH: usize = 32;
pub(crate) const MAP_RELEASE_CHUNK: usize = 32;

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
/// Monotonic runtime flag on pure-scalar maps (`key_is_str == false && val_is_ref == false`)
/// indicating that every value ever inserted into this map snapshot is a valid boolean (`0 | 1`).
pub(crate) const MAP_FLAG_ALL_BOOL_VALUES: u8 = 4;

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

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NodeKind {
    Flat = 0,
    Branch = 1,
    Collision = 2,
}

pub(super) struct MapTraceWindow {
    pub map_index: u32,
    pub start: usize,
    pub limit: usize,
    pub young_only: bool,
}

pub(super) struct MarkState<'a> {
    pub marks: &'a mut [u64],
    pub pending: &'a mut usize,
    pub worklist: *mut u32,
    pub worklist_cap: usize,
    pub overflowed: &'a mut bool,
}

pub(super) use super::map_insert::{build_hamt_bulk, insert_into_node};
pub(crate) use super::map_node::HamtNodeRef;
pub(super) use super::map_remove::{
    RemoveOutcome, drain_map_nodes_chunk, release_map_nodes_chunk, release_nodes_bounded_for_drop,
    remove_from_node,
};
