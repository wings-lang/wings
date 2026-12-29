use std::env;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

pub(super) const DEFAULT_MAX_BYTES: u64 = 512 * 1024 * 1024;
pub(super) const DEFAULT_MAX_ENTRIES: usize = 256;
pub(super) const USED_MARKER: &str = ".used";
pub(super) const LOCK_FILE: &str = ".lock";
const ORPHAN_NO_LOCK_GRACE: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug)]
pub(super) struct CacheLimits {
    pub max_bytes: u64,
    pub max_entries: usize,
}

impl CacheLimits {
    pub(super) fn from_env() -> Self {
        let max_bytes = env::var("WINGS_CACHE_MAX_BYTES")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(DEFAULT_MAX_BYTES);
        let max_entries = env::var("WINGS_CACHE_MAX_ENTRIES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_ENTRIES);
        Self {
            max_bytes,
            max_entries,
        }
    }
}

pub(super) fn touch_used(marker: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(marker)
        .ok()?;
    let _ = file.set_modified(SystemTime::now());
    Some(file)
}

pub(super) fn lock_entry_shared(entry: &Path) -> Option<File> {
    let marker = entry.join(USED_MARKER);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&marker)
        .ok()?;
    file.lock_shared().ok()?;
    if !entry.join("artifact").exists() {
        return None;
    }
    let _ = file.set_modified(SystemTime::now());
    Some(file)
}

fn dir_size(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size(&entry.path()));
    }
    total
}

fn entry_used_time(entry: &Path) -> SystemTime {
    fs::metadata(entry.join(USED_MARKER))
        .or_else(|_| fs::metadata(entry))
        .and_then(|meta| meta.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn sweep_orphaned_staging(root: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with(".tmp-") && !name_str.starts_with(".evict-") {
            continue;
        }
        let path = entry.path();
        let lock_path = path.join(LOCK_FILE);
        if let Ok(lock_file) = OpenOptions::new().read(true).write(true).open(&lock_path) {
            if lock_file.try_lock().is_ok() {
                let _ = fs::remove_dir_all(&path);
            }
            continue;
        }
        // Staging/evict directory without a lock file (e.g. crashed mid-create):
        // remove only once past the safety grace window.
        let stale = fs::metadata(&path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= ORPHAN_NO_LOCK_GRACE);
        if stale {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

struct EntryInfo {
    name: String,
    path: PathBuf,
    bytes: u64,
    used_at: SystemTime,
}

/// Reclaims orphaned staging directories and evicts oldest-used unlocked cache
/// entries until the cache fits within `limits`, never touching `protected_key`
/// or any entry currently held under a shared reader lock.
pub(super) fn evict_excess(root: &Path, protected_key: &str, limits: CacheLimits) {
    static EVICT_SEQ: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now();
    sweep_orphaned_staging(root, now);

    let Ok(read_dir) = fs::read_dir(root) else {
        return;
    };
    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    for dir_entry in read_dir.flatten() {
        let name = dir_entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with('.') {
            continue;
        }
        let path = dir_entry.path();
        if !path.is_dir() {
            continue;
        }
        let bytes = dir_size(&path);
        let used_at = entry_used_time(&path);
        total_bytes = total_bytes.saturating_add(bytes);
        entries.push(EntryInfo {
            name: name_str.to_owned(),
            path,
            bytes,
            used_at,
        });
    }
    if total_bytes <= limits.max_bytes && entries.len() <= limits.max_entries {
        return;
    }
    entries.sort_by_key(|item| item.used_at);
    let mut remaining_entries = entries.len();
    for candidate in entries {
        if total_bytes <= limits.max_bytes && remaining_entries <= limits.max_entries {
            break;
        }
        if candidate.name == protected_key {
            continue;
        }
        let marker = candidate.path.join(USED_MARKER);
        let Ok(lock_file) = OpenOptions::new().read(true).write(true).open(&marker) else {
            // Entry without a marker (incomplete or legacy): rename out if idle.
            let seq = EVICT_SEQ.fetch_add(1, Ordering::Relaxed);
            let trash = root.join(format!(".evict-{}-{seq}", std::process::id()));
            if fs::rename(&candidate.path, &trash).is_ok() {
                let _ = fs::remove_dir_all(&trash);
                total_bytes = total_bytes.saturating_sub(candidate.bytes);
                remaining_entries = remaining_entries.saturating_sub(1);
            }
            continue;
        };
        // Non-blocking exclusive lock: skips entries actively read by another process/thread.
        if lock_file.try_lock().is_err() {
            continue;
        }
        let seq = EVICT_SEQ.fetch_add(1, Ordering::Relaxed);
        let trash = root.join(format!(".evict-{}-{seq}", std::process::id()));
        if fs::rename(&candidate.path, &trash).is_ok() {
            drop(lock_file);
            let _ = fs::remove_dir_all(&trash);
            total_bytes = total_bytes.saturating_sub(candidate.bytes);
            remaining_entries = remaining_entries.saturating_sub(1);
        }
    }
}
