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

/// 128-bit SipHash-1-3 key for `map<str, V>` string keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MapHashSeed {
    k0: u64,
    k1: u64,
}

impl MapHashSeed {
    #[cfg(test)]
    #[inline]
    pub(crate) const fn from_keys(k0: u64, k1: u64) -> Self {
        Self { k0, k1 }
    }

    pub(crate) fn random() -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};

        let s0 = RandomState::new();
        let s1 = RandomState::new();
        let mut h0 = s0.build_hasher();
        h0.write_u64(0x9e37_79b9_7f4a_7c15);
        let mut h1 = s1.build_hasher();
        h1.write_u64(0xbf58_476d_1ce4_e5b9);
        Self {
            k0: h0.finish(),
            k1: h1.finish(),
        }
    }

    #[inline]
    pub(crate) const fn from_u64(seed: u64) -> Self {
        Self {
            k0: hash_scalar_key(seed ^ 0x243f_6a88_85a3_08d3),
            k1: hash_scalar_key(seed.wrapping_add(0x1319_8a2e_0370_7344)),
        }
    }
}

/// Process-wide randomly seeded SipHash-1-3 key used by actors without an
/// explicit deterministic seed override.
pub(crate) fn process_map_hash_seed() -> MapHashSeed {
    static SEED: std::sync::OnceLock<MapHashSeed> = std::sync::OnceLock::new();
    *SEED.get_or_init(MapHashSeed::random)
}

/// Streaming SipHash-1-3 hasher for `map<str, V>` keys.
///
/// Produces identical digests regardless of chunk boundaries so long string
/// keys can be hashed in `STR_CHUNK` slices with preemption checkpoints.
#[derive(Clone, Copy)]
pub(crate) struct StrMapHasher {
    v0: u64,
    v1: u64,
    v2: u64,
    v3: u64,
    tail: [u8; 8],
    tail_len: usize,
    length: usize,
}

impl StrMapHasher {
    #[inline]
    pub(crate) const fn new(seed: MapHashSeed) -> Self {
        Self {
            v0: 0x736f_6d65_7073_6575 ^ seed.k0,
            v1: 0x646f_7261_6e64_6f6d ^ seed.k1,
            v2: 0x6c79_6765_6e65_7261 ^ seed.k0,
            v3: 0x7465_6462_7974_6573 ^ seed.k1,
            tail: [0; 8],
            tail_len: 0,
            length: 0,
        }
    }

    #[inline]
    fn sipround(&mut self) {
        self.v0 = self.v0.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(13);
        self.v1 ^= self.v0;
        self.v0 = self.v0.rotate_left(32);
        self.v2 = self.v2.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(16);
        self.v3 ^= self.v2;
        self.v0 = self.v0.wrapping_add(self.v3);
        self.v3 = self.v3.rotate_left(21);
        self.v3 ^= self.v0;
        self.v2 = self.v2.wrapping_add(self.v1);
        self.v1 = self.v1.rotate_left(17);
        self.v1 ^= self.v2;
        self.v2 = self.v2.rotate_left(32);
    }

    #[inline]
    fn compress(&mut self, m: u64) {
        self.v3 ^= m;
        self.sipround();
        self.v0 ^= m;
    }

    pub(crate) fn update(&mut self, mut bytes: &[u8]) {
        self.length = self.length.wrapping_add(bytes.len());
        if self.tail_len > 0 {
            let need = 8 - self.tail_len;
            let take = need.min(bytes.len());
            self.tail[self.tail_len..self.tail_len + take].copy_from_slice(&bytes[..take]);
            self.tail_len += take;
            bytes = &bytes[take..];
            if self.tail_len == 8 {
                let m = u64::from_le_bytes(self.tail);
                self.tail_len = 0;
                self.compress(m);
            }
        }
        while bytes.len() >= 8 {
            let (chunk, rest) = bytes.split_at(8);
            let m = u64::from_le_bytes(chunk.try_into().expect("8-byte chunk"));
            self.compress(m);
            bytes = rest;
        }
        if !bytes.is_empty() {
            self.tail[..bytes.len()].copy_from_slice(bytes);
            self.tail_len = bytes.len();
        }
    }

    #[inline]
    pub(crate) fn finish(mut self) -> u64 {
        let mut b = ((self.length as u64) & 0xff) << 56;
        for (idx, &byte) in self.tail[..self.tail_len].iter().enumerate() {
            b |= u64::from(byte) << (idx * 8);
        }
        self.compress(b);
        self.v2 ^= 0xff;
        self.sipround();
        self.sipround();
        self.sipround();
        self.v0 ^ self.v1 ^ self.v2 ^ self.v3
    }
}

#[cfg(test)]
#[inline]
pub(crate) fn hash_str_key(seed: MapHashSeed, bytes: &[u8]) -> u64 {
    let mut hasher = StrMapHasher::new(seed);
    hasher.update(bytes);
    hasher.finish()
}

#[inline]
pub(crate) const fn hash_scalar_key(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn siphash13_matches_reference_vectors_and_is_chunk_invariant() {
        use std::hash::{DefaultHasher, Hasher};

        // Cross-check against Rust std's `DefaultHasher` (SipHash-1-3 with key `(0, 0)`)
        // across lengths 0..64, plus verify official key `(00..0f)` empty-input vector
        // and streaming chunk-boundary invariance.
        let zero_seed = MapHashSeed::from_keys(0, 0);
        let full_msg: Vec<u8> = (0u8..64).collect();
        for len in 0..=full_msg.len() {
            let slice = &full_msg[..len];
            let mut ref_hasher = DefaultHasher::new();
            ref_hasher.write(slice);
            let want = ref_hasher.finish();
            assert_eq!(
                hash_str_key(zero_seed, slice),
                want,
                "SipHash-1-3 len={len}"
            );
        }

        // Standard SipHash-1-3 reference vector for key `00 01 ... 0f` and empty input.
        let key_seed = MapHashSeed::from_keys(0x0706_0504_0302_0100, 0x0f0e_0d0c_0b0a_0908);
        assert_eq!(hash_str_key(key_seed, b""), 0xabac_0158_050f_c4dc);

        for len in 0..=full_msg.len() {
            let slice = &full_msg[..len];
            let want = hash_str_key(key_seed, slice);
            let mut h1 = StrMapHasher::new(key_seed);
            for b in slice.chunks(1) {
                h1.update(b);
            }
            assert_eq!(h1.finish(), want, "1-byte stream len={len}");
            let mut h3 = StrMapHasher::new(key_seed);
            for b in slice.chunks(3) {
                h3.update(b);
            }
            assert_eq!(h3.finish(), want, "3-byte stream len={len}");
        }

        // Long string crossing multiple `STR_CHUNK` (256 B) boundaries.
        let long: Vec<u8> = (0..1031).map(|i| ((i * 31 + 7) & 0xff) as u8).collect();
        let one_shot = hash_str_key(key_seed, &long);
        for step in [1usize, 7, 8, 63, 255, 256, 257, 512] {
            let mut streamed = StrMapHasher::new(key_seed);
            for chunk in long.chunks(step) {
                streamed.update(chunk);
            }
            assert_eq!(streamed.finish(), one_shot, "chunk step={step}");
        }
    }

    #[test]
    fn distinct_seeds_produce_distinct_string_hashes() {
        let s1 = MapHashSeed::from_u64(1);
        let s2 = MapHashSeed::from_u64(2);
        let mut diffs = 0usize;
        for i in 0..64 {
            let key = format!("user-key-{i}");
            if hash_str_key(s1, key.as_bytes()) != hash_str_key(s2, key.as_bytes()) {
                diffs += 1;
            }
        }
        assert_eq!(diffs, 64);
    }
}
