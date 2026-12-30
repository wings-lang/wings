use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

/// Minimum file size eligible for metadata-keyed digest caching.
/// Covers `libwings_runtime.a` (~16 MiB) and large `cc` binaries while keeping
/// small wrapper scripts/binaries on direct hashing.
pub(super) const DIGEST_CACHE_MIN_BYTES: u64 = 1024 * 1024;
const MAX_INDEX_ENTRIES: usize = 64;
const INDEX_FILE: &str = ".file-digests-v1";
const INDEX_LOCK_FILE: &str = ".file-digests.lock";
const INDEX_HEADER: &str = "wings-file-digests-v1";
const MAX_HASH_ATTEMPTS: usize = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileFingerprint {
    canonical_path_hex: String,
    dev: u64,
    ino: u64,
    len: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

#[derive(Clone, Debug)]
struct DigestEntry {
    fingerprint: FileFingerprint,
    digest: [u8; 32],
    last_used_sec: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DigestOutcome {
    pub digest: [u8; 32],
    #[cfg(test)]
    pub cache_hit: bool,
}

pub(super) fn file_digest(cache_root: Option<&Path>, path: &Path) -> Option<DigestOutcome> {
    file_digest_with_threshold(cache_root, path, DIGEST_CACHE_MIN_BYTES)
}

pub(super) fn file_digest_with_threshold(
    cache_root: Option<&Path>,
    path: &Path,
    min_bytes: u64,
) -> Option<DigestOutcome> {
    let canonical = fs::canonicalize(path).ok()?;
    let path_hex = hex_encode(canonical.as_os_str().as_encoded_bytes());

    for attempt in 0..MAX_HASH_ATTEMPTS {
        let mut file = File::open(&canonical).ok()?;
        let meta_before = file.metadata().ok()?;
        if !meta_before.is_file() {
            return None;
        }
        let path_meta_before = fs::metadata(&canonical).ok()?;
        let consistent_before = same_file_stamp(&meta_before, &path_meta_before);
        let cacheable = consistent_before
            && meta_before.len() >= min_bytes
            && cache_root.is_some()
            && is_reliable_local_fs(&file);
        let fp_before = fingerprint(&path_hex, &meta_before);

        if cacheable
            && let Some(root) = cache_root
            && let Some(cached) = lookup_index(root, &fp_before)
            && let Ok(path_meta_check) = fs::metadata(&canonical)
            && same_file_stamp(&meta_before, &path_meta_check)
        {
            return Some(DigestOutcome {
                digest: cached,
                #[cfg(test)]
                cache_hit: true,
            });
        }

        let digest = hash_open_file(&mut file)?;
        let meta_after = file.metadata().ok()?;
        let path_meta_after = fs::metadata(&canonical).ok()?;
        if same_file_stamp(&meta_before, &meta_after)
            && same_file_stamp(&meta_before, &path_meta_after)
        {
            if cacheable && let Some(root) = cache_root {
                let _ = store_index(root, fp_before, digest);
            }
            return Some(DigestOutcome {
                digest,
                #[cfg(test)]
                cache_hit: false,
            });
        }
        if attempt + 1 == MAX_HASH_ATTEMPTS {
            // File kept changing while reading; return the freshly computed digest
            // without polluting the metadata cache.
            return Some(DigestOutcome {
                digest,
                #[cfg(test)]
                cache_hit: false,
            });
        }
    }
    None
}

fn hash_open_file(file: &mut File) -> Option<[u8; 32]> {
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(hasher.finalize().into())
}

fn fingerprint(canonical_path_hex: &str, meta: &Metadata) -> FileFingerprint {
    FileFingerprint {
        canonical_path_hex: canonical_path_hex.to_owned(),
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime_sec: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime_sec: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    }
}

fn same_file_stamp(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev()
        && a.ino() == b.ino()
        && a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

fn is_reliable_local_fs(file: &File) -> bool {
    let Ok(st) = rustix::fs::fstatfs(file) else {
        return false;
    };
    #[cfg(target_os = "macos")]
    {
        // `MNT_LOCAL` is `0x0000_1000` on Darwin.
        const MNT_LOCAL: u32 = 0x0000_1000;
        if (st.f_flags & MNT_LOCAL) == 0 {
            return false;
        }
        let raw = &st.f_fstypename;
        let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
        let name: Vec<u8> = raw[..len].iter().map(|&c| c as u8).collect();
        matches!(
            name.as_slice(),
            b"apfs" | b"hfs" | b"ufs" | b"tmpfs" | b"zfs"
        )
    }
    #[cfg(target_os = "linux")]
    {
        // Known local Linux filesystems with reliable inode + nanosecond mtime/ctime.
        // Excludes NFS, SMB/CIFS, FUSE, 9P, FAT/VFAT, and virtual filesystems.
        const EXT4_SUPER_MAGIC: i64 = 0xEF53;
        const XFS_SUPER_MAGIC: i64 = 0x5846_5342;
        const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
        const TMPFS_MAGIC: i64 = 0x0102_1994;
        const OVERLAYFS_SUPER_MAGIC: i64 = 0x794C_7630;
        const F2FS_SUPER_MAGIC: i64 = 0xF2F5_2010;
        const ZFS_SUPER_MAGIC: i64 = 0x2FC1_2FC1;
        const BCACHEFS_SUPER_MAGIC: i64 = 0xCA45_1A4E;
        matches!(
            st.f_type as i64,
            EXT4_SUPER_MAGIC
                | XFS_SUPER_MAGIC
                | BTRFS_SUPER_MAGIC
                | TMPFS_MAGIC
                | OVERLAYFS_SUPER_MAGIC
                | F2FS_SUPER_MAGIC
                | ZFS_SUPER_MAGIC
                | BCACHEFS_SUPER_MAGIC
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = st;
        false
    }
}

fn read_index(root: &Path) -> Option<Vec<DigestEntry>> {
    let text = fs::read_to_string(root.join(INDEX_FILE)).ok()?;
    let mut lines = text.lines();
    if lines.next()? != INDEX_HEADER {
        return None;
    }
    let mut entries = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let canonical_path_hex = parts.next()?.to_owned();
        let dev = parts.next()?.parse::<u64>().ok()?;
        let ino = parts.next()?.parse::<u64>().ok()?;
        let len = parts.next()?.parse::<u64>().ok()?;
        let mtime_sec = parts.next()?.parse::<i64>().ok()?;
        let mtime_nsec = parts.next()?.parse::<i64>().ok()?;
        let ctime_sec = parts.next()?.parse::<i64>().ok()?;
        let ctime_nsec = parts.next()?.parse::<i64>().ok()?;
        let last_used_sec = parts.next()?.parse::<u64>().ok()?;
        let digest = hex_decode_32(parts.next()?)?;
        if parts.next().is_some() {
            return None;
        }
        entries.push(DigestEntry {
            fingerprint: FileFingerprint {
                canonical_path_hex,
                dev,
                ino,
                len,
                mtime_sec,
                mtime_nsec,
                ctime_sec,
                ctime_nsec,
            },
            digest,
            last_used_sec,
        });
    }
    Some(entries)
}

fn lookup_index(root: &Path, fp: &FileFingerprint) -> Option<[u8; 32]> {
    let entries = read_index(root)?;
    entries
        .into_iter()
        .find(|e| e.fingerprint == *fp)
        .map(|e| e.digest)
}

fn store_index(root: &Path, fp: FileFingerprint, digest: [u8; 32]) -> Result<(), ()> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    fs::create_dir_all(root).map_err(|_| ())?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(root.join(INDEX_LOCK_FILE))
        .map_err(|_| ())?;
    lock.lock().map_err(|_| ())?;

    let mut entries = read_index(root).unwrap_or_default();
    let now_sec = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    // Replace existing entry for the same canonical path so stale fingerprints for
    // the same file do not consume capacity.
    entries.retain(|e| e.fingerprint.canonical_path_hex != fp.canonical_path_hex);
    entries.push(DigestEntry {
        fingerprint: fp,
        digest,
        last_used_sec: now_sec,
    });
    if entries.len() > MAX_INDEX_ENTRIES {
        entries.sort_by_key(|e| e.last_used_sec);
        let drop_count = entries.len() - MAX_INDEX_ENTRIES;
        entries.drain(..drop_count);
    }

    let mut encoded = String::with_capacity(INDEX_HEADER.len() + 1 + entries.len() * 192);
    encoded.push_str(INDEX_HEADER);
    encoded.push('\n');
    for entry in &entries {
        let f = &entry.fingerprint;
        use std::fmt::Write as _;
        let _ = writeln!(
            encoded,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            f.canonical_path_hex,
            f.dev,
            f.ino,
            f.len,
            f.mtime_sec,
            f.mtime_nsec,
            f.ctime_sec,
            f.ctime_nsec,
            entry.last_used_sec,
            hex_encode(&entry.digest),
        );
    }

    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = root.join(format!(".file-digests.tmp.{}.{seq}", std::process::id()));
    let write_res = (|| -> std::io::Result<()> {
        let mut out = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        out.write_all(encoded.as_bytes())?;
        out.flush()?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(());
    }
    if fs::rename(&tmp, root.join(INDEX_FILE)).is_err() {
        let _ = fs::remove_file(&tmp);
        return Err(());
    }
    Ok(())
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for (idx, slot) in out.iter_mut().enumerate() {
        let hi = hex_nibble(bytes[idx * 2])?;
        let lo = hex_nibble(bytes[idx * 2 + 1])?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}
