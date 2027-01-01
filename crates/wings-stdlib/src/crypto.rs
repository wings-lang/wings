//! Zero-dependency pure Rust SHA-256 (FIPS 180-4), HMAC-SHA-256 (RFC 2104),
//! and constant-time byte comparison primitives designed for chunked,
//! preemptible execution over managed byte buffers.

const BLOCK_LEN: usize = 64;
pub const SHA256_LEN: usize = 32;

const H0: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const K: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

/// Incremental SHA-256 state machine (FIPS 180-4).
#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; BLOCK_LEN],
    buf_len: usize,
    total_bytes: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub const fn new() -> Self {
        Self {
            state: H0,
            buf: [0; BLOCK_LEN],
            buf_len: 0,
            total_bytes: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.total_bytes = self.total_bytes.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let need = BLOCK_LEN - self.buf_len;
            let take = data.len().min(need);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == BLOCK_LEN {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= BLOCK_LEN {
            let mut block = [0u8; BLOCK_LEN];
            block.copy_from_slice(&data[..BLOCK_LEN]);
            self.compress(&block);
            data = &data[BLOCK_LEN..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    pub fn finalize(mut self) -> [u8; SHA256_LEN] {
        let total_bits = self.total_bytes.wrapping_mul(8);
        self.buf[self.buf_len] = 0x80;
        self.buf_len += 1;
        if self.buf_len > BLOCK_LEN - 8 {
            self.buf[self.buf_len..BLOCK_LEN].fill(0);
            let block = self.buf;
            self.compress(&block);
            self.buf_len = 0;
        }
        self.buf[self.buf_len..BLOCK_LEN - 8].fill(0);
        self.buf[BLOCK_LEN - 8..BLOCK_LEN].copy_from_slice(&total_bits.to_be_bytes());
        let block = self.buf;
        self.compress(&block);

        let mut out = [0u8; SHA256_LEN];
        for (i, word) in self.state.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn digest(data: &[u8]) -> [u8; SHA256_LEN] {
        let mut hasher = Self::new();
        hasher.update(data);
        hasher.finalize()
    }

    fn compress(&mut self, block: &[u8; BLOCK_LEN]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
}

/// Incremental key absorber for HMAC-SHA-256, allowing chunked key ingestion
/// even when the key exceeds the 64-byte SHA-256 block length.
pub struct HmacKey {
    raw: [u8; BLOCK_LEN],
    raw_len: usize,
    hasher: Sha256,
    hash_key: bool,
}

impl HmacKey {
    pub const fn new(total_key_len: usize) -> Self {
        Self {
            raw: [0; BLOCK_LEN],
            raw_len: 0,
            hasher: Sha256::new(),
            hash_key: total_key_len > BLOCK_LEN,
        }
    }

    pub fn update(&mut self, chunk: &[u8]) {
        if self.hash_key {
            self.hasher.update(chunk);
        } else {
            let end = self.raw_len + chunk.len();
            debug_assert!(end <= BLOCK_LEN);
            self.raw[self.raw_len..end].copy_from_slice(chunk);
            self.raw_len = end;
        }
    }

    pub fn finish(self) -> HmacSha256 {
        let mut key_block = [0u8; BLOCK_LEN];
        if self.hash_key {
            let digest = self.hasher.finalize();
            key_block[..SHA256_LEN].copy_from_slice(&digest);
        } else {
            key_block = self.raw;
        }
        let mut ipad = [0u8; BLOCK_LEN];
        let mut outer_key = [0u8; BLOCK_LEN];
        for i in 0..BLOCK_LEN {
            ipad[i] = key_block[i] ^ 0x36;
            outer_key[i] = key_block[i] ^ 0x5c;
        }
        let mut inner = Sha256::new();
        inner.update(&ipad);
        HmacSha256 { inner, outer_key }
    }
}

/// Incremental HMAC-SHA-256 state machine (RFC 2104).
pub struct HmacSha256 {
    inner: Sha256,
    outer_key: [u8; BLOCK_LEN],
}

impl HmacSha256 {
    pub fn new(key: &[u8]) -> Self {
        let mut builder = HmacKey::new(key.len());
        builder.update(key);
        builder.finish()
    }

    pub fn update(&mut self, chunk: &[u8]) {
        self.inner.update(chunk);
    }

    pub fn finalize(self) -> [u8; SHA256_LEN] {
        let inner_digest = self.inner.finalize();
        let mut outer = Sha256::new();
        outer.update(&self.outer_key);
        outer.update(&inner_digest);
        outer.finalize()
    }

    pub fn mac(key: &[u8], data: &[u8]) -> [u8; SHA256_LEN] {
        let mut hmac = Self::new(key);
        hmac.update(data);
        hmac.finalize()
    }
}

/// Constant-time XOR accumulator over two equal-length byte slices.
/// Uses `std::hint::black_box` to inhibit compiler short-circuit optimizations.
pub fn ct_xor_chunk(a: &[u8], b: &[u8]) -> u8 {
    debug_assert_eq!(a.len(), b.len());
    let mut diff: u8 = 0;
    for (&left, &right) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(left ^ right);
    }
    std::hint::black_box(diff)
}

/// Constant-time equality over two byte slices when their lengths match.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    ct_xor_chunk(a, b) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    fn from_hex(hex: &str) -> Vec<u8> {
        let bytes = hex.as_bytes();
        assert_eq!(bytes.len() % 2, 0);
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[hi, lo]| {
                let h = char::from(hi).to_digit(16).unwrap();
                let l = char::from(lo).to_digit(16).unwrap();
                (h * 16 + l) as u8
            })
            .collect()
    }

    #[test]
    fn nist_sha256_vectors() {
        assert_eq!(
            to_hex(&Sha256::digest(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            to_hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            to_hex(&Sha256::digest(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            to_hex(&Sha256::digest(
                b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"
            )),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
        // 1_000_000 'a' bytes (chunked)
        let mut hasher = Sha256::new();
        let chunk = [b'a'; 256];
        for _ in 0..(1_000_000 / 256) {
            hasher.update(&chunk);
        }
        hasher.update(&chunk[..(1_000_000 % 256)]);
        assert_eq!(
            to_hex(&hasher.finalize()),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
    }

    #[test]
    fn rfc4231_hmac_sha256_all_seven_vectors() {
        // Test Case 1
        assert_eq!(
            to_hex(&HmacSha256::mac(&[0x0b; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Test Case 2
        assert_eq!(
            to_hex(&HmacSha256::mac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test Case 3
        assert_eq!(
            to_hex(&HmacSha256::mac(&[0xaa; 20], &[0xdd; 50])),
            "773ea91e36800e46854db8ebd09181a72959098b3ef8c122d9635514ced565fe"
        );
        // Test Case 4
        let key4 = from_hex("0102030405060708090a0b0c0d0e0f10111213141516171819");
        assert_eq!(
            to_hex(&HmacSha256::mac(&key4, &[0xcd; 50])),
            "82558a389a443c0ea4cc819899f2083a85f0faa3e578f8077a2e3ff46729665b"
        );
        // Test Case 5 (truncated to 128 bits in RFC, verify full 32 bytes prefix)
        assert!(
            to_hex(&HmacSha256::mac(&[0x0c; 20], b"Test With Truncation"))
                .starts_with("a3b6167473100ee06e0c796c2955552b")
        );
        // Test Case 6 (131-byte key > block size, also test chunked HmacKey)
        let key6 = [0xaa; 131];
        let data6 = b"Test Using Larger Than Block-Size Key - Hash Key First";
        let expected6 = "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54";
        assert_eq!(to_hex(&HmacSha256::mac(&key6, data6)), expected6);
        let mut kb = HmacKey::new(key6.len());
        for part in key6.chunks(17) {
            kb.update(part);
        }
        let mut mac = kb.finish();
        for part in data6.chunks(13) {
            mac.update(part);
        }
        assert_eq!(to_hex(&mac.finalize()), expected6);
        // Test Case 7 (131-byte key + 152-byte data)
        assert_eq!(
            to_hex(&HmacSha256::mac(
                &[0xaa; 131],
                b"This is a test using a larger than block-size key and a larger than block-size data. The key needs to be hashed before being used by the HMAC algorithm."
            )),
            "9b09ffa71b942fcb27635fbcd5b0e944bfdc63644f0713938a7f51535c3a35e2"
        );
    }

    #[test]
    fn sha256_chunked_matches_one_shot_across_boundaries() {
        let mut buf = Vec::with_capacity(8192);
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..8192 {
            x = x
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            buf.push((x >> 56) as u8);
        }
        let mut lengths: Vec<usize> = (0..=260).collect();
        lengths.extend([
            511, 512, 513, 1023, 1024, 1025, 4095, 4096, 4097, 8191, 8192,
        ]);
        for len in lengths {
            let input = &buf[..len];
            let oneshot = Sha256::digest(input);
            let mut inc = Sha256::new();
            for chunk in input.chunks(256) {
                inc.update(chunk);
            }
            assert_eq!(inc.finalize(), oneshot, "256B chunked len={len}");
        }
    }

    #[test]
    fn constant_time_eq_behaves_correctly() {
        assert!(ct_eq(b"", b""));
        assert!(ct_eq(b"secret-tag-1234", b"secret-tag-1234"));
        assert!(!ct_eq(b"secret-tag-1234", b"secret-tag-1235"));
        assert!(!ct_eq(b"secret-tag-1234", b"Secret-tag-1234"));
        assert!(!ct_eq(b"short", b"longer"));
        assert_eq!(ct_xor_chunk(b"abcd", b"abcd"), 0);
        assert_ne!(ct_xor_chunk(b"abcd", b"abce"), 0);
    }
}
