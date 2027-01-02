//! Controlled read-only configuration and secrets host capability (`config.get`).
//!
//! Snapshots allowlisted environment variables (`--config-env`) and/or a
//! flat secrets directory (`--secrets-dir`) at startup into memory that is
//! zeroized on drop and redacted from debug/observability outputs.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::{Ordering, compiler_fence};

use crate::host::hostcall::{HostCapability, HostcallContext, HostcallError, HostcallResponse};

pub const CONFIG_CAPABILITY: &str = "config.get";
pub const MAX_CONFIG_KEY_BYTES: usize = 128;
pub const MAX_CONFIG_KEYS: usize = 256;
pub const MAX_CONFIG_VALUE_BYTES: usize = 16 << 10;
pub const MAX_CONFIG_TOTAL_BYTES: usize = 256 << 10;

/// Environment variable names that belong to runtime control planes and must
/// never be exposed to application actors via `--config-env`.
const DENIED_ENV_KEYS: &[&str] = &["WINGS_ADMIN_TOKEN"];

/// Validates a configuration key name: 1..=128 ASCII bytes from `[A-Za-z0-9._-]`,
/// rejecting hidden leading dots and `..` path segments.
pub fn valid_config_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_CONFIG_KEY_BYTES
        && !key.starts_with('.')
        && !key.contains("..")
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn is_denied_env_key(key: &str) -> bool {
    DENIED_ENV_KEYS
        .iter()
        .any(|denied| key.eq_ignore_ascii_case(denied))
        || key
            .as_bytes()
            .get(..12)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"WINGS_ADMIN_"))
}

/// Byte buffer zeroized with volatile writes when dropped and always redacted
/// in `Debug` output.
pub struct ZeroizedBytes(Vec<u8>);

impl ZeroizedBytes {
    fn from_vec(mut bytes: Vec<u8>) -> Self {
        bytes.shrink_to_fit();
        Self(bytes)
    }

    fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for ZeroizedBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "<redacted:{}-bytes>", self.0.len())
    }
}

impl Drop for ZeroizedBytes {
    fn drop(&mut self) {
        for byte in &mut self.0 {
            // SAFETY: `byte` is a valid, aligned, mutable reference to an initialized element of `self.0`.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        compiler_fence(Ordering::SeqCst);
    }
}

/// Immutable, startup-loaded configuration and secrets snapshot served via
/// synchronous `hostcall("config.get", ...)`.
pub struct ConfigCapability {
    entries: BTreeMap<String, ZeroizedBytes>,
}

impl fmt::Debug for ConfigCapability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfigCapability")
            .field("keys", &self.entries.len())
            .finish()
    }
}

impl ConfigCapability {
    pub fn from_map(entries: BTreeMap<String, Vec<u8>>) -> Result<Self, String> {
        if entries.len() > MAX_CONFIG_KEYS {
            return Err(format!(
                "configuration exceeds maximum of {MAX_CONFIG_KEYS} keys"
            ));
        }
        let mut total_bytes = 0usize;
        let mut stored = BTreeMap::new();
        for (key, value) in entries {
            if !valid_config_key(&key) {
                return Err(format!("invalid config key '{key}'"));
            }
            if value.len() > MAX_CONFIG_VALUE_BYTES {
                return Err(format!(
                    "config value for '{key}' exceeds {MAX_CONFIG_VALUE_BYTES} bytes"
                ));
            }
            total_bytes = total_bytes
                .checked_add(value.len())
                .filter(|total| *total <= MAX_CONFIG_TOTAL_BYTES)
                .ok_or_else(|| {
                    format!("total configuration bytes exceed {MAX_CONFIG_TOTAL_BYTES}")
                })?;
            stored.insert(key, ZeroizedBytes::from_vec(value));
        }
        Ok(Self { entries: stored })
    }

    pub fn from_env_allowlist(keys: &[String]) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        load_env_into(keys, &mut map)?;
        Self::from_map(map)
    }

    /// Reads top-level regular files in `dir`, rejecting symlinks, hidden
    /// files, subdirectories, invalid key names, and oversized payloads.
    /// A single trailing `\n` or `\r\n` is stripped from each secret file.
    pub fn from_secrets_dir(dir: &Path) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        load_secrets_dir_into(dir, &mut map)?;
        Self::from_map(map)
    }

    /// Loads and merges `--config-env` and/or `--secrets-dir`, failing at
    /// startup if any key appears in both sources.
    pub fn load(env_keys: Option<&[String]>, secrets_dir: Option<&Path>) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        if let Some(keys) = env_keys {
            load_env_into(keys, &mut map)?;
        }
        if let Some(dir) = secrets_dir {
            load_secrets_dir_into(dir, &mut map)?;
        }
        Self::from_map(map)
    }
}

fn load_env_into(keys: &[String], out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    if keys.len() > MAX_CONFIG_KEYS {
        return Err(format!(
            "--config-env exceeds maximum of {MAX_CONFIG_KEYS} keys"
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for key in keys {
        if !valid_config_key(key) {
            return Err(format!("invalid --config-env key '{key}'"));
        }
        if is_denied_env_key(key) {
            return Err(format!(
                "--config-env refuses reserved runtime secret '{key}'"
            ));
        }
        if !seen.insert(key.as_str()) {
            return Err(format!("duplicate --config-env key '{key}'"));
        }
        if let Some(val) = std::env::var_os(key) {
            let bytes = val.as_bytes().to_vec();
            if bytes.len() > MAX_CONFIG_VALUE_BYTES {
                return Err(format!(
                    "--config-env value for '{key}' exceeds {MAX_CONFIG_VALUE_BYTES} bytes"
                ));
            }
            if out.insert(key.clone(), bytes).is_some() {
                return Err(format!("duplicate config key '{key}'"));
            }
        }
    }
    Ok(())
}

fn load_secrets_dir_into(dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<(), String> {
    let dir_meta =
        fs::symlink_metadata(dir).map_err(|e| format!("--secrets-dir {}: {e}", dir.display()))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(format!(
            "--secrets-dir {} must be a real directory",
            dir.display()
        ));
    }
    let entries = fs::read_dir(dir).map_err(|e| format!("--secrets-dir {}: {e}", dir.display()))?;
    let mut count = 0usize;
    for entry in entries {
        let entry = entry.map_err(|e| format!("--secrets-dir {}: {e}", dir.display()))?;
        let file_name = entry.file_name();
        let name = file_name
            .to_str()
            .ok_or_else(|| "--secrets-dir contains non-UTF-8 filename".to_string())?;
        if name.starts_with('.') || !valid_config_key(name) {
            return Err(format!(
                "--secrets-dir rejects hidden or invalid secret name '{name}'"
            ));
        }
        count += 1;
        if count > MAX_CONFIG_KEYS {
            return Err(format!(
                "--secrets-dir exceeds maximum of {MAX_CONFIG_KEYS} secrets"
            ));
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("--secrets-dir secret '{name}': {e}"))?;
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(format!(
                "--secrets-dir rejects symlink or non-regular entry '{name}'"
            ));
        }
        if meta.len() > MAX_CONFIG_VALUE_BYTES as u64 {
            return Err(format!(
                "--secrets-dir secret '{name}' exceeds {MAX_CONFIG_VALUE_BYTES} bytes"
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(|e| format!("--secrets-dir open '{name}': {e}"))?;
        let fd_meta = file
            .metadata()
            .map_err(|e| format!("--secrets-dir stat '{name}': {e}"))?;
        if !fd_meta.is_file() {
            return Err(format!("--secrets-dir rejects non-regular entry '{name}'"));
        }
        let mut buf = Vec::new();
        file.take((MAX_CONFIG_VALUE_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| format!("--secrets-dir read '{name}': {e}"))?;
        if buf.len() > MAX_CONFIG_VALUE_BYTES {
            return Err(format!(
                "--secrets-dir secret '{name}' exceeds {MAX_CONFIG_VALUE_BYTES} bytes"
            ));
        }
        if buf.ends_with(b"\r\n") {
            buf.truncate(buf.len() - 2);
        } else if buf.ends_with(b"\n") {
            buf.pop();
        }
        if out.insert(name.to_owned(), buf).is_some() {
            return Err(format!(
                "duplicate config key '{name}' across --config-env and --secrets-dir"
            ));
        }
    }
    Ok(())
}

impl HostCapability for ConfigCapability {
    fn name(&self) -> &str {
        CONFIG_CAPABILITY
    }

    fn invoke(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        if payload.is_empty() || payload.len() > MAX_CONFIG_KEY_BYTES {
            return Err(HostcallError::ExecutionFailed(format!(
                "config.get key must be 1..={MAX_CONFIG_KEY_BYTES} bytes"
            )));
        }
        let key = std::str::from_utf8(payload).map_err(|_| {
            HostcallError::ExecutionFailed("config.get key must be valid UTF-8".into())
        })?;
        if !valid_config_key(key) {
            return Err(HostcallError::ExecutionFailed(
                "config.get key contains invalid characters".into(),
            ));
        }
        match self.entries.get(key) {
            None => context.respond(&[0]),
            Some(value) => {
                let raw = value.as_slice();
                HostcallResponse::read_bounded(context, 1 + raw.len(), |buf| {
                    buf[0] = 1;
                    buf[1..].copy_from_slice(raw);
                    Ok(())
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CancellationToken, CapabilityGrant, HostCapabilityRegistry, ResourceAccount, Resources,
    };
    use std::os::unix::fs::symlink;
    use std::sync::Arc;
    use std::time::Duration;

    fn test_accounts(bytes: u64) -> (ResourceAccount, ResourceAccount) {
        let limits = Resources {
            bytes,
            processes: 4,
            messages: 4,
            requests: 4,
        };
        let runtime = ResourceAccount::runtime(limits);
        let process = runtime.tenant(limits).unwrap().process(limits).unwrap();
        (runtime, process)
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wings-config-test-{}-{tag}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wire_protocol_redaction_and_three_level_accounting() {
        let mut map = BTreeMap::new();
        map.insert("API_KEY".into(), b"super-secret-value".to_vec());
        let cap = ConfigCapability::from_map(map).unwrap();

        // Debug output must never leak secret values.
        let debug = format!("{cap:?}");
        assert!(!debug.contains("super-secret-value"), "{debug}");
        let z = ZeroizedBytes::from_vec(b"top-secret".to_vec());
        assert!(!format!("{z:?}").contains("top-secret"));

        let (runtime, process) = test_accounts(64);
        let registry = HostCapabilityRegistry::new();
        registry.register(Arc::new(cap));
        let grant = CapabilityGrant::new([CONFIG_CAPABILITY]);
        let cancel = CancellationToken::default();

        // Hit returns 0x01 || value.
        let hit = registry
            .call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                CONFIG_CAPABILITY,
                b"API_KEY",
            )
            .unwrap();
        assert_eq!(hit.as_slice()[0], 1);
        assert_eq!(&hit.as_slice()[1..], b"super-secret-value");
        assert_eq!(runtime.used().bytes, 19);
        drop(hit);
        assert_eq!(runtime.used(), Resources::default());

        // Miss returns 0x00 without distinguishing absent vs non-allowlisted.
        let miss = registry
            .call(
                &grant,
                &process,
                &cancel,
                Duration::from_secs(1),
                CONFIG_CAPABILITY,
                b"MISSING_KEY",
            )
            .unwrap();
        assert_eq!(miss.as_slice(), &[0]);
        drop(miss);
        assert_eq!(runtime.used(), Resources::default());

        // Invalid key payload fails cleanly.
        for bad in [&[][..], b".hidden", b"bad/key", &[b'a'; 129]] {
            assert!(matches!(
                registry.call(
                    &grant,
                    &process,
                    &cancel,
                    Duration::from_secs(1),
                    CONFIG_CAPABILITY,
                    bad,
                ),
                Err(HostcallError::ExecutionFailed(_))
            ));
        }

        // Quota exhaustion rolls back cleanly.
        let (_rt2, tight) = test_accounts(8);
        assert!(matches!(
            registry.call(
                &grant,
                &tight,
                &cancel,
                Duration::from_secs(1),
                CONFIG_CAPABILITY,
                b"API_KEY",
            ),
            Err(HostcallError::ResourceExhausted(_))
        ));
    }

    #[test]
    fn env_denylist_and_secrets_dir_validation() {
        // WINGS_ADMIN_TOKEN must be rejected.
        let err = ConfigCapability::from_env_allowlist(&["WINGS_ADMIN_TOKEN".into()]).unwrap_err();
        assert!(err.contains("reserved"), "{err}");
        assert!(ConfigCapability::from_env_allowlist(&["wings_admin_token".into()]).is_err());

        // Secrets dir happy path: strips single trailing \n / \r\n.
        let dir = temp_dir("ok");
        fs::write(dir.join("DB_PASS"), b"s3cr3t\n").unwrap();
        fs::write(dir.join("CRLF_KEY"), b"line\r\n").unwrap();
        fs::write(dir.join("RAW_BIN"), b"raw").unwrap();
        let cap = ConfigCapability::from_secrets_dir(&dir).unwrap();
        assert_eq!(cap.entries.get("DB_PASS").unwrap().as_slice(), b"s3cr3t");
        assert_eq!(cap.entries.get("CRLF_KEY").unwrap().as_slice(), b"line");
        assert_eq!(cap.entries.get("RAW_BIN").unwrap().as_slice(), b"raw");
        let _ = fs::remove_dir_all(&dir);

        // Symlink inside secrets dir is rejected.
        let sym_dir = temp_dir("sym");
        let target = sym_dir.with_extension("target");
        fs::write(&target, b"outside").unwrap();
        symlink(&target, sym_dir.join("LINKED")).unwrap();
        assert!(ConfigCapability::from_secrets_dir(&sym_dir).is_err());
        let _ = fs::remove_dir_all(&sym_dir);
        let _ = fs::remove_file(&target);

        // Hidden file is rejected.
        let hid_dir = temp_dir("hidden");
        fs::write(hid_dir.join(".env"), b"nope").unwrap();
        assert!(ConfigCapability::from_secrets_dir(&hid_dir).is_err());
        let _ = fs::remove_dir_all(&hid_dir);

        // Oversized file (> 16 KiB) is rejected.
        let big_dir = temp_dir("big");
        fs::write(
            big_dir.join("TOO_BIG"),
            vec![b'x'; MAX_CONFIG_VALUE_BYTES + 1],
        )
        .unwrap();
        assert!(ConfigCapability::from_secrets_dir(&big_dir).is_err());
        let _ = fs::remove_dir_all(&big_dir);

        // Key conflict between --config-env and --secrets-dir is rejected.
        let conflict_dir = temp_dir("conflict");
        fs::write(conflict_dir.join("PATH"), b"from-file").unwrap();
        assert!(
            ConfigCapability::load(Some(&["PATH".into()]), Some(&conflict_dir))
                .unwrap_err()
                .contains("duplicate config key")
        );
        let _ = fs::remove_dir_all(&conflict_dir);
    }
}
