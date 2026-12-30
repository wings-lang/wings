mod digest;
mod evict;

use std::env;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use digest::file_digest;
use evict::{CacheLimits, LOCK_FILE, USED_MARKER, evict_excess, lock_entry_shared, touch_used};
use sha2::{Digest, Sha256};
use wings_sema::Analysis;
use wings_sema::module::ModuleAnalysis;

const CACHE_FORMAT: &[u8] = b"wings-build-cache-v3";

struct Staging {
    root: PathBuf,
    _lock: File,
}

impl Staging {
    fn new(root: &Path) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..64 {
            let index = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!(".tmp-{}-{index}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    let lock = match OpenOptions::new()
                        .read(true)
                        .write(true)
                        .create(true)
                        .truncate(false)
                        .open(path.join(LOCK_FILE))
                    {
                        Ok(file) if file.try_lock().is_ok() => file,
                        _ => {
                            let _ = fs::remove_dir_all(&path);
                            return None;
                        }
                    };
                    return Some(Self {
                        root: path,
                        _lock: lock,
                    });
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }

    fn entry_dir(&self) -> PathBuf {
        self.root.join("entry")
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub(super) fn build(
    result: &ModuleAnalysis,
    analysis: &Analysis,
    action: &str,
    output: &Path,
    listener: Option<wings_compiler::Listener>,
    runtime: Option<&Path>,
    frozen: bool,
) -> Result<(), String> {
    let directory = action != "build-exe";
    if frozen || output.symlink_metadata().is_ok() {
        return direct_build(analysis, action, output, listener, runtime);
    }
    let Some(root) = cache_root() else {
        return direct_build(analysis, action, output, listener, runtime);
    };
    let Some(key) = cache_key(result, analysis, action, listener, runtime, Some(&root)) else {
        return direct_build(analysis, action, output, listener, runtime);
    };
    let entry = root.join(&key);
    let cached = entry.join("artifact");
    if let Some(_shared_lock) = lock_entry_shared(&entry) {
        if copy_artifact(&cached, output, directory).is_ok() {
            return Ok(());
        }
        if output.symlink_metadata().is_ok() {
            remove_output(output, directory);
        }
    }
    if fs::create_dir_all(&root).is_err() {
        return direct_build(analysis, action, output, listener, runtime);
    }
    let Some(staging) = Staging::new(&root) else {
        return direct_build(analysis, action, output, listener, runtime);
    };
    let staged_entry = staging.entry_dir();
    if fs::create_dir(&staged_entry).is_err() {
        return direct_build(analysis, action, output, listener, runtime);
    }
    let artifact = staged_entry.join("artifact");
    direct_build(analysis, action, &artifact, listener, runtime)?;
    let _ = touch_used(&staged_entry.join(USED_MARKER));
    let published = publish_entry(&entry, &staged_entry);
    let copy_result = if published {
        if let Some(_shared_lock) = lock_entry_shared(&entry) {
            copy_artifact(&cached, output, directory)
        } else {
            copy_artifact(&artifact, output, directory)
        }
    } else {
        copy_artifact(&artifact, output, directory)
    };
    if published {
        evict_excess(&root, &key, CacheLimits::from_env());
    }
    copy_result
}

fn direct_build(
    analysis: &Analysis,
    action: &str,
    output: &Path,
    listener: Option<wings_compiler::Listener>,
    runtime: Option<&Path>,
) -> Result<(), String> {
    match action {
        "build" => wings_compiler::build(analysis, output),
        "build-app" => wings_compiler::build_app(analysis, output),
        "build-exe" => {
            let runtime = runtime.ok_or("missing runtime archive")?;
            wings_compiler::build_exe(analysis, output, runtime, listener)
        }
        _ => Err(format!("unknown build action {action}")),
    }
}

/// Atomically publishes the completed staged entry directory (`artifact` +
/// `.used`) into `entry`. Readers never observe a partially populated entry.
fn publish_entry(entry: &Path, staged_entry: &Path) -> bool {
    if entry.join("artifact").exists() {
        return true;
    }
    match fs::rename(staged_entry, entry) {
        Ok(()) => true,
        Err(_) => entry.join("artifact").exists(),
    }
}

fn copy_artifact(source: &Path, output: &Path, directory: bool) -> Result<(), String> {
    if directory {
        fs::create_dir(output)
            .map_err(|error| format!("create new artifact directory: {error}"))?;
        if let Err(error) = copy_directory(source, output) {
            let _ = fs::remove_dir_all(output);
            return Err(format!("copy cached artifact: {error}"));
        }
        return Ok(());
    }
    if output.symlink_metadata().is_ok() {
        return Err(format!("output already exists: {}", output.display()));
    }
    if let Err(error) = fs::copy(source, output) {
        let _ = fs::remove_file(output);
        return Err(format!("copy cached executable: {error}"));
    }
    Ok(())
}

fn copy_directory(source: &Path, target: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let destination = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fs::create_dir(&destination)?;
            copy_directory(&entry.path(), &destination)?;
        } else {
            fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

fn remove_output(output: &Path, directory: bool) {
    if directory {
        let _ = fs::remove_dir_all(output);
    } else {
        let _ = fs::remove_file(output);
    }
}

fn cache_root() -> Option<PathBuf> {
    if let Some(directory) = env::var_os("WINGS_CACHE_DIR").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(directory).join("builds"));
    }
    let base = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(env::temp_dir);
    Some(base.join("wings/builds"))
}

fn resolve_cc_path() -> Option<PathBuf> {
    let cc = PathBuf::from(env::var_os("CC").unwrap_or_else(|| "cc".into()));
    if cc.components().count() > 1 {
        let abs = if cc.is_relative() {
            std::path::absolute(&cc).ok()?
        } else {
            cc
        };
        return abs.is_file().then_some(abs);
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(&cc);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn hash_file_digest(hasher: &mut Sha256, cache_root: Option<&Path>, path: &Path) -> Option<()> {
    let outcome = file_digest(cache_root, path)?;
    hasher.update(outcome.digest);
    Some(())
}

fn cache_key(
    result: &ModuleAnalysis,
    analysis: &Analysis,
    action: &str,
    listener: Option<wings_compiler::Listener>,
    runtime: Option<&Path>,
    cache_root: Option<&Path>,
) -> Option<String> {
    // Native C port builds depend on external system headers and link libraries
    // (`#include <...>` / `-l...`) whose transitive inputs cannot be tracked
    // reliably without a full preprocessor depfile; bypass only those builds.
    if analysis
        .actor_tables
        .iter()
        .any(|table| !table.native.is_empty())
    {
        return None;
    }
    let mut hasher = Sha256::new();
    field(&mut hasher, CACHE_FORMAT);
    field(&mut hasher, env!("CARGO_PKG_VERSION").as_bytes());
    field(&mut hasher, env::consts::OS.as_bytes());
    field(&mut hasher, env::consts::ARCH.as_bytes());
    if let Ok(opt) = env::var("WINGS_OPT")
        && !opt.trim().is_empty()
    {
        field(&mut hasher, opt.trim().to_ascii_lowercase().as_bytes());
    } else {
        field(&mut hasher, b"default");
    }
    if let Ok(executable) = env::current_exe()
        && let Ok(metadata) = executable.metadata()
    {
        hasher.update(metadata.len().to_le_bytes());
        if let Ok(modified) = metadata.modified()
            && let Ok(duration) = modified.duration_since(std::time::UNIX_EPOCH)
        {
            hasher.update(duration.as_secs().to_le_bytes());
            hasher.update(duration.subsec_nanos().to_le_bytes());
        }
    }
    field(&mut hasher, action.as_bytes());
    field(
        &mut hasher,
        match listener {
            None => b"",
            Some(wings_compiler::Listener::Http) => b"http",
            Some(wings_compiler::Listener::Tcp) => b"tcp",
        },
    );
    if action == "build-exe" {
        let cc_path = resolve_cc_path()?;
        let cc_canon = fs::canonicalize(&cc_path).unwrap_or(cc_path);
        field(&mut hasher, cc_canon.as_os_str().as_encoded_bytes());
        hash_file_digest(&mut hasher, cache_root, &cc_canon)?;
        for var in [
            "SDKROOT",
            "LIBRARY_PATH",
            "CPATH",
            "C_INCLUDE_PATH",
            "WINGS_KEEP_SYMBOLS",
        ] {
            if let Some(val) = env::var_os(var) {
                field(&mut hasher, var.as_bytes());
                field(&mut hasher, val.as_encoded_bytes());
            }
        }
    }
    field(
        &mut hasher,
        analysis.http_route.as_deref().unwrap_or("").as_bytes(),
    );
    match &analysis.rpc {
        Some(rpc) => {
            hasher.update([1]);
            hasher.update((rpc.len() as u64).to_le_bytes());
            for entry in rpc {
                field(&mut hasher, entry.as_bytes());
            }
        }
        None => hasher.update([0]),
    }
    hasher.update((analysis.actor_exports.len() as u64).to_le_bytes());
    for (name, actor) in &analysis.actor_exports {
        field(&mut hasher, name.as_bytes());
        field(&mut hasher, actor.as_bytes());
    }
    field(&mut hasher, format!("{:?}", analysis.target).as_bytes());
    let mut sources: Vec<_> = result.sources.iter().collect();
    sources.sort_by(|left, right| {
        left.0
            .as_os_str()
            .as_encoded_bytes()
            .cmp(right.0.as_os_str().as_encoded_bytes())
    });
    hasher.update((sources.len() as u64).to_le_bytes());
    for (path, text) in sources {
        field(&mut hasher, path.as_os_str().as_encoded_bytes());
        field(&mut hasher, text.as_bytes());
    }
    field(&mut hasher, result.entry.as_os_str().as_encoded_bytes());
    if let Some(runtime) = runtime {
        hash_file_digest(&mut hasher, cache_root, runtime)?;
    }
    Some(format!("{:x}", hasher.finalize()))
}

fn field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn build_exe_cache_key_tracks_resolved_cc_contents_and_runtime_archive() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let src_path = temp.path().join("main.wings");
        fs::write(&src_path, "actor Main { pub on ping -> int => 1 }\n").unwrap();
        let result = wings_project::analyze_input(&src_path, false);
        let analysis = result.analysis.as_ref().unwrap();

        let fake_cc = temp.path().join("my-cc");
        let runtime_a = temp.path().join("libwings_runtime.a");
        fs::write(&fake_cc, b"#!/bin/sh\n# v1\n").unwrap();
        fs::write(&runtime_a, b"archive-v1").unwrap();

        let prev_cc = env::var_os("CC");
        // SAFETY: Serialized by `ENV_LOCK` across tests in this module.
        unsafe { env::set_var("CC", &fake_cc) };
        let key1 = cache_key(&result, analysis, "build-exe", None, Some(&runtime_a), None).unwrap();
        let key1_repeat =
            cache_key(&result, analysis, "build-exe", None, Some(&runtime_a), None).unwrap();
        assert_eq!(key1, key1_repeat);

        // Same `CC` string, modified toolchain binary contents -> different key.
        fs::write(&fake_cc, b"#!/bin/sh\n# v2\n").unwrap();
        let key2 = cache_key(&result, analysis, "build-exe", None, Some(&runtime_a), None).unwrap();
        assert_ne!(key1, key2);

        // Modified runtime archive contents -> different key.
        fs::write(&runtime_a, b"archive-v2").unwrap();
        let key3 = cache_key(&result, analysis, "build-exe", None, Some(&runtime_a), None).unwrap();
        assert_ne!(key2, key3);

        match prev_cc {
            Some(val) => unsafe { env::set_var("CC", val) },
            None => unsafe { env::remove_var("CC") },
        }
    }

    #[test]
    fn cache_key_bypasses_only_native_port_builds() {
        let temp = tempfile::tempdir().unwrap();
        let plain_path = temp.path().join("plain.wings");
        fs::write(&plain_path, "actor Plain { pub on ping -> int => 1 }\n").unwrap();
        let plain_res = wings_project::analyze_input(&plain_path, false);
        let plain_analysis = plain_res.analysis.as_ref().unwrap();
        assert!(cache_key(&plain_res, plain_analysis, "build-app", None, None, None).is_some());

        let mut native_analysis = plain_analysis.clone();
        native_analysis.actor_tables[0]
            .native
            .push(wings_analysis::native::Library {
                name: "m".into(),
                header: "math".into(),
                link: "m".into(),
                resources: Vec::new(),
                functions: Vec::new(),
            });
        assert!(cache_key(&plain_res, &native_analysis, "build-app", None, None, None).is_none());
    }

    #[test]
    fn cache_eviction_respects_lru_skips_in_use_and_reclaims_crash_staging() {
        let root = tempfile::tempdir().unwrap();
        let cache = root.path();

        // Populate 3 cached entries with staggered modification times.
        let make_entry = |name: &str, payload: &[u8], age_secs: u64| {
            let entry = cache.join(name);
            fs::create_dir_all(&entry).unwrap();
            fs::write(entry.join("artifact"), payload).unwrap();
            let marker = entry.join(USED_MARKER);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&marker)
                .unwrap();
            let ts = std::time::SystemTime::now() - std::time::Duration::from_secs(age_secs);
            file.set_modified(ts).unwrap();
        };
        make_entry("oldest_pinned", &[1u8; 4096], 300);
        make_entry("middle_idle", &[2u8; 4096], 200);
        make_entry("newest_active", &[3u8; 4096], 10);

        // Simulate a crashed staging directory (unlocked `.lock`) and an active live staging.
        let crashed = cache.join(".tmp-999999-0");
        fs::create_dir_all(&crashed).unwrap();
        fs::write(crashed.join(LOCK_FILE), b"").unwrap();
        fs::write(crashed.join("partial"), b"half").unwrap();
        let active_staging = Staging::new(cache).unwrap();

        // Pin `oldest_pinned` with a shared reader lock as if a concurrent copy is reading it.
        let pinned_lock = lock_entry_shared(&cache.join("oldest_pinned")).unwrap();
        // Reset its mtime back to oldest so LRU wants to evict it first.
        pinned_lock
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(300))
            .unwrap();

        evict_excess(
            cache,
            "newest_active",
            CacheLimits {
                max_bytes: 9000,
                max_entries: 2,
            },
        );

        // Crashed staging is reclaimed; live staging is preserved.
        assert!(
            !crashed.exists(),
            "unlocked crash staging must be reclaimed"
        );
        assert!(
            active_staging.root.exists(),
            "active locked staging must never be deleted"
        );
        // `oldest_pinned` was in use under shared lock -> skipped; `middle_idle` evicted; `newest_active` protected.
        assert!(
            cache.join("oldest_pinned/artifact").exists(),
            "in-use cache entry must not be evicted"
        );
        assert!(
            !cache.join("middle_idle").exists(),
            "idle stale cache entry must be evicted"
        );
        assert!(
            cache.join("newest_active/artifact").exists(),
            "protected active cache entry must remain"
        );

        // Once reader releases shared lock, a tighter eviction reclaims `oldest_pinned`.
        drop(pinned_lock);
        evict_excess(
            cache,
            "newest_active",
            CacheLimits {
                max_bytes: 5000,
                max_entries: 1,
            },
        );
        assert!(!cache.join("oldest_pinned").exists());
        assert!(cache.join("newest_active/artifact").exists());
        drop(active_staging);
    }

    #[test]
    fn concurrent_cache_builds_never_expose_partial_artifacts() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let cache_dir = temp.path().join("cache");
        let src_path = temp.path().join("main.wings");
        fs::write(&src_path, "actor Main { pub on ping -> int => 7 }\n").unwrap();
        let result = wings_project::analyze_input(&src_path, false);
        let analysis = result.analysis.as_ref().unwrap();

        let prev_cache = env::var_os("WINGS_CACHE_DIR");
        let prev_entries = env::var_os("WINGS_CACHE_MAX_ENTRIES");
        // SAFETY: Serialized by `ENV_LOCK`.
        unsafe {
            env::set_var("WINGS_CACHE_DIR", &cache_dir);
            env::set_var("WINGS_CACHE_MAX_ENTRIES", "4");
        }

        let outputs: Vec<PathBuf> = (0..6)
            .map(|i| temp.path().join(format!("out-{i}")))
            .collect();
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for out in &outputs {
                handles.push(scope.spawn(|| {
                    build(&result, analysis, "build", out, None, None, false).unwrap();
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        });

        let expected_manifest = fs::read(outputs[0].join(wings_artifact::MANIFEST_FILE)).unwrap();
        let expected_obj = fs::read(outputs[0].join(wings_artifact::library_name())).unwrap();
        assert!(!expected_manifest.is_empty());
        assert!(!expected_obj.is_empty());
        for out in &outputs[1..] {
            assert_eq!(
                fs::read(out.join(wings_artifact::MANIFEST_FILE)).unwrap(),
                expected_manifest
            );
            assert_eq!(
                fs::read(out.join(wings_artifact::library_name())).unwrap(),
                expected_obj
            );
        }

        match prev_cache {
            Some(v) => unsafe { env::set_var("WINGS_CACHE_DIR", v) },
            None => unsafe { env::remove_var("WINGS_CACHE_DIR") },
        }
        match prev_entries {
            Some(v) => unsafe { env::set_var("WINGS_CACHE_MAX_ENTRIES", v) },
            None => unsafe { env::remove_var("WINGS_CACHE_MAX_ENTRIES") },
        }
    }

    #[test]
    fn large_file_digest_cache_handles_same_length_rewrite_atomic_replace_concurrency_and_corruption()
     {
        use std::io::Write;
        let temp = tempfile::tempdir().unwrap();
        let cache_dir = temp.path().join("builds");
        let threshold = 64 * 1024u64;
        let big = temp.path().join("libwings_runtime.a");

        // Initial large file: miss, then hit.
        let mut payload_v1 = vec![0x41u8; (threshold + 4096) as usize];
        fs::write(&big, &payload_v1).unwrap();
        let first = digest::file_digest_with_threshold(Some(&cache_dir), &big, threshold).unwrap();
        assert!(!first.cache_hit);
        let second = digest::file_digest_with_threshold(Some(&cache_dir), &big, threshold).unwrap();
        assert!(second.cache_hit);
        assert_eq!(first.digest, second.digest);

        // Same-length in-place overwrite (Wait briefly or change ctime/mtime via rewrite).
        // Writing to the file updates mtime/ctime even when file length is unchanged.
        std::thread::sleep(std::time::Duration::from_millis(2));
        payload_v1[1234] ^= 0xff;
        {
            let mut f = OpenOptions::new().write(true).open(&big).unwrap();
            f.write_all(&payload_v1).unwrap();
            f.flush().unwrap();
        }
        let after_rewrite =
            digest::file_digest_with_threshold(Some(&cache_dir), &big, threshold).unwrap();
        assert!(
            !after_rewrite.cache_hit,
            "same-length overwrite must invalidate cached digest"
        );
        assert_ne!(after_rewrite.digest, first.digest);
        let after_rewrite_hit =
            digest::file_digest_with_threshold(Some(&cache_dir), &big, threshold).unwrap();
        assert!(after_rewrite_hit.cache_hit);
        assert_eq!(after_rewrite_hit.digest, after_rewrite.digest);

        // Atomic replacement via rename (same length, new inode).
        let replacement = temp.path().join("libwings_runtime.a.new");
        let mut payload_v3 = payload_v1.clone();
        payload_v3[4096] ^= 0x55;
        fs::write(&replacement, &payload_v3).unwrap();
        fs::rename(&replacement, &big).unwrap();
        let after_replace =
            digest::file_digest_with_threshold(Some(&cache_dir), &big, threshold).unwrap();
        assert!(
            !after_replace.cache_hit,
            "atomic rename replacement must invalidate cached digest"
        );
        assert_ne!(after_replace.digest, after_rewrite.digest);

        // Corrupt index file: gracefully falls back to direct hashing and heals index.
        fs::write(cache_dir.join(".file-digests-v1"), b"{not valid index\n").unwrap();
        let after_corrupt =
            digest::file_digest_with_threshold(Some(&cache_dir), &big, threshold).unwrap();
        assert!(!after_corrupt.cache_hit);
        assert_eq!(after_corrupt.digest, after_replace.digest);
        let after_heal =
            digest::file_digest_with_threshold(Some(&cache_dir), &big, threshold).unwrap();
        assert!(after_heal.cache_hit);
        assert_eq!(after_heal.digest, after_replace.digest);

        // Concurrent digest index updates across multiple large files never corrupt the index.
        let files: Vec<PathBuf> = (0..8)
            .map(|i| {
                let p = temp.path().join(format!("archive-{i}.a"));
                let mut data = vec![i as u8; (threshold + 1024) as usize];
                data[0] = (i as u8).wrapping_mul(17);
                fs::write(&p, &data).unwrap();
                p
            })
            .collect();
        std::thread::scope(|scope| {
            for p in &files {
                scope.spawn(|| {
                    for _ in 0..4 {
                        let out =
                            digest::file_digest_with_threshold(Some(&cache_dir), p, threshold)
                                .unwrap();
                        let direct =
                            digest::file_digest_with_threshold(None, p, threshold).unwrap();
                        assert_eq!(out.digest, direct.digest);
                    }
                });
            }
        });
        for p in &files {
            let cached =
                digest::file_digest_with_threshold(Some(&cache_dir), p, threshold).unwrap();
            let direct = digest::file_digest_with_threshold(None, p, threshold).unwrap();
            assert_eq!(cached.digest, direct.digest);
        }

        // Small files below threshold always hash directly without hitting the index.
        let small = temp.path().join("small-cc");
        fs::write(&small, b"#!/bin/sh\necho hi\n").unwrap();
        let s1 = digest::file_digest_with_threshold(Some(&cache_dir), &small, threshold).unwrap();
        let s2 = digest::file_digest_with_threshold(Some(&cache_dir), &small, threshold).unwrap();
        assert!(!s1.cache_hit && !s2.cache_hit);
        assert_eq!(s1.digest, s2.digest);
    }

    #[test]
    fn frozen_build_bypasses_cache_directory() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let temp = tempfile::tempdir().unwrap();
        let cache_dir = temp.path().join("frozen-cache");
        let src_path = temp.path().join("main.wings");
        let out_path = temp.path().join("out");
        fs::write(&src_path, "actor Main { pub on ping -> int => 9 }\n").unwrap();
        let result = wings_project::analyze_input(&src_path, false);
        let analysis = result.analysis.as_ref().unwrap();

        let prev_cache = env::var_os("WINGS_CACHE_DIR");
        // SAFETY: Serialized by `ENV_LOCK`.
        unsafe { env::set_var("WINGS_CACHE_DIR", &cache_dir) };
        build(&result, analysis, "build", &out_path, None, None, true).unwrap();
        assert!(
            !cache_dir.exists(),
            "--frozen build must bypass cache completely"
        );
        match prev_cache {
            Some(v) => unsafe { env::set_var("WINGS_CACHE_DIR", v) },
            None => unsafe { env::remove_var("WINGS_CACHE_DIR") },
        }
    }
}
