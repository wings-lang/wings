use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};
use wings_sema::Analysis;
use wings_sema::module::ModuleAnalysis;

const CACHE_FORMAT: &[u8] = b"wings-build-cache-v2";

struct Staging(PathBuf);

impl Staging {
    fn new(root: &Path) -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..64 {
            let index = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = root.join(format!(".tmp-{}-{index}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Some(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return None,
            }
        }
        None
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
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
    let Some(key) = cache_key(result, analysis, action, listener, runtime) else {
        return direct_build(analysis, action, output, listener, runtime);
    };
    let entry = root.join(key);
    let cached = entry.join("artifact");
    if cached.exists() {
        if copy_artifact(&cached, output, directory).is_ok() {
            return Ok(());
        }
        if output.symlink_metadata().is_ok() {
            remove_output(output, directory);
        }
        let _ = fs::remove_dir_all(&entry);
    }
    if fs::create_dir_all(&root).is_err() {
        return direct_build(analysis, action, output, listener, runtime);
    }
    let Some(staging) = Staging::new(&root) else {
        return direct_build(analysis, action, output, listener, runtime);
    };
    let artifact = staging.path().join("artifact");
    direct_build(analysis, action, &artifact, listener, runtime)?;
    let source = store(&entry, &artifact).unwrap_or(artifact);
    copy_artifact(&source, output, directory)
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

fn store(entry: &Path, artifact: &Path) -> Option<PathBuf> {
    let cached = entry.join("artifact");
    if cached.exists() {
        return Some(cached);
    }
    fs::create_dir_all(entry).ok()?;
    match fs::rename(artifact, &cached) {
        Ok(()) => Some(cached),
        Err(_) if cached.exists() => Some(cached),
        Err(_) => None,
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

fn hash_file_contents(hasher: &mut Sha256, path: &Path) -> Option<()> {
    let mut file = fs::File::open(path).ok()?;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Some(())
}

fn cache_key(
    result: &ModuleAnalysis,
    analysis: &Analysis,
    action: &str,
    listener: Option<wings_compiler::Listener>,
    runtime: Option<&Path>,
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
        hash_file_contents(&mut hasher, &cc_canon)?;
        for var in ["SDKROOT", "LIBRARY_PATH", "CPATH", "C_INCLUDE_PATH"] {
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
        hash_file_contents(&mut hasher, runtime)?;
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
        let key1 = cache_key(&result, analysis, "build-exe", None, Some(&runtime_a)).unwrap();
        let key1_repeat =
            cache_key(&result, analysis, "build-exe", None, Some(&runtime_a)).unwrap();
        assert_eq!(key1, key1_repeat);

        // Same `CC` string, modified toolchain binary contents -> different key.
        fs::write(&fake_cc, b"#!/bin/sh\n# v2\n").unwrap();
        let key2 = cache_key(&result, analysis, "build-exe", None, Some(&runtime_a)).unwrap();
        assert_ne!(key1, key2);

        // Modified runtime archive contents -> different key.
        fs::write(&runtime_a, b"archive-v2").unwrap();
        let key3 = cache_key(&result, analysis, "build-exe", None, Some(&runtime_a)).unwrap();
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
        assert!(cache_key(&plain_res, plain_analysis, "build-app", None, None).is_some());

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
        assert!(cache_key(&plain_res, &native_analysis, "build-app", None, None).is_none());
    }
}
