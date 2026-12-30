use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::num::NonZeroU16;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::host::hostcall::MAX_HOSTCALL_PAYLOAD_BYTES;
use crate::{AsyncHostCapability, HostcallContext, HostcallError, HostcallResponse, Resources};

pub const STORE_CAPABILITY: &str = "io.store";
const MAX_BYTES: usize = MAX_HOSTCALL_PAYLOAD_BYTES;
const SCRATCH_BYTES: usize = 2 * MAX_BYTES + 16 * 1024;
#[cfg(test)]
const TEMP_FILE: &str = ".wings-store.tmp";
const KEY_LOCK_SHARDS: usize = 64;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreStats {
    pub reads: u64,
    pub writes: u64,
    pub lock_wait_ns: u64,
    pub max_lock_wait_ns: u64,
    pub persist_ns: u64,
    pub max_persist_ns: u64,
}

struct StoreCounters {
    reads: AtomicU64,
    writes: AtomicU64,
    lock_wait_ns: AtomicU64,
    max_lock_wait_ns: AtomicU64,
    persist_ns: AtomicU64,
    max_persist_ns: AtomicU64,
}

impl StoreCounters {
    const fn new() -> Self {
        Self {
            reads: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            lock_wait_ns: AtomicU64::new(0),
            max_lock_wait_ns: AtomicU64::new(0),
            persist_ns: AtomicU64::new(0),
            max_persist_ns: AtomicU64::new(0),
        }
    }

    fn record_lock_wait(&self, ns: u64) {
        self.lock_wait_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_lock_wait_ns.fetch_max(ns, Ordering::Relaxed);
    }

    fn record_persist(&self, ns: u64) {
        self.persist_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_persist_ns.fetch_max(ns, Ordering::Relaxed);
    }

    fn snapshot(&self) -> StoreStats {
        StoreStats {
            reads: self.reads.load(Ordering::Relaxed),
            writes: self.writes.load(Ordering::Relaxed),
            lock_wait_ns: self.lock_wait_ns.load(Ordering::Relaxed),
            max_lock_wait_ns: self.max_lock_wait_ns.load(Ordering::Relaxed),
            persist_ns: self.persist_ns.load(Ordering::Relaxed),
            max_persist_ns: self.max_persist_ns.load(Ordering::Relaxed),
        }
    }
}

pub struct StoreCapability {
    root: PathBuf,
    directory: File,
    key_locks: [Mutex<()>; KEY_LOCK_SHARDS],
    _lock: File,
    stats: StoreCounters,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request<'data> {
    key: NonZeroU16,
    expected: Option<u64>,
    #[serde(borrow)]
    value: Option<&'data RawValue>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record<'data> {
    revision: u64,
    #[serde(borrow)]
    value: Option<&'data RawValue>,
}

fn failure(error: impl std::fmt::Display) -> HostcallError {
    HostcallError::ExecutionFailed(format!("io.store: {error}"))
}

const STORE_FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const STORE_FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn store_fnv1a_update(mut state: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        state ^= u64::from(byte);
        state = state.wrapping_mul(STORE_FNV_PRIME);
    }
    state
}

fn checksum(key: NonZeroU16, data: &[u8]) -> [u8; 8] {
    store_fnv1a_update(
        store_fnv1a_update(STORE_FNV_OFFSET, &key.get().to_le_bytes()),
        data,
    )
    .to_le_bytes()
}

const EMPTY_RECORD_JSON: &[u8] = br#"{"revision":0,"value":null}"#;

struct BoundedVecWriter<'a> {
    buf: &'a mut Vec<u8>,
    limit: usize,
}

impl Write for BoundedVecWriter<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.buf.len().saturating_add(data.len()) > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "payload too large",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl StoreCapability {
    pub fn open(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let directory = File::open(&root)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join(".wings-store.lock"))?;
        // SAFETY: `lock` is a live open file descriptor owned by this function.
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(name) = name.to_str()
                && name.starts_with(".wings-store")
                && name.ends_with(".tmp")
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(Self {
            root,
            directory,
            key_locks: std::array::from_fn(|_| Mutex::new(())),
            _lock: lock,
            stats: StoreCounters::new(),
        })
    }

    pub fn stats(&self) -> StoreStats {
        self.stats.snapshot()
    }

    fn temp_path(&self, key: NonZeroU16) -> PathBuf {
        self.root.join(format!(".wings-store.{key}.tmp"))
    }

    fn read_raw(path: &Path, key: NonZeroU16) -> Result<Option<Vec<u8>>, HostcallError> {
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result.map_err(failure)?,
        };
        let metadata = file.metadata().map_err(failure)?;
        if !metadata.is_file() || !(9..=MAX_BYTES as u64 + 8).contains(&metadata.len()) {
            return Err(failure("invalid store file"));
        }
        let mut digest = [0; 8];
        let data_len = metadata.len() as usize - 8;
        let mut data = Vec::new();
        data.try_reserve_exact(data_len)
            .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
        data.resize(data_len, 0);
        file.read_exact(&mut digest).map_err(failure)?;
        file.read_exact(&mut data).map_err(failure)?;
        if digest != checksum(key, &data) {
            return Err(failure("checksum mismatch"));
        }
        Ok(Some(data))
    }

    fn replace(
        &self,
        context: &HostcallContext<'_>,
        path: &Path,
        key: NonZeroU16,
        data: &[u8],
    ) -> Result<(), HostcallError> {
        let temp = self.temp_path(key);
        if let Err(error) = fs::remove_file(&temp)
            && error.kind() != io::ErrorKind::NotFound
        {
            return Err(failure(error));
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(failure)?;
        let write_result = file
            .write_all(&checksum(key, data))
            .and_then(|()| file.write_all(data))
            .and_then(|()| file.sync_all())
            .map_err(failure);
        if let Err(error) = write_result {
            drop(file);
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        drop(file);
        if let Err(error) = context.check_control() {
            let _ = fs::remove_file(&temp);
            return Err(error);
        }
        fs::rename(&temp, path).map_err(failure)?;
        self.directory.sync_all().map_err(failure)
    }
}

impl AsyncHostCapability for StoreCapability {
    fn name(&self) -> &str {
        STORE_CAPABILITY
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        context.check_control()?;
        if payload.len() > MAX_BYTES {
            return Err(HostcallError::PayloadTooLarge);
        }
        let _scratch = context
            .account
            .reserve(Resources {
                bytes: SCRATCH_BYTES as u64,
                ..Resources::default()
            })
            .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
        let request: Request<'_> = serde_json::from_slice(payload).map_err(failure)?;
        let key = request.key;
        let path = self.root.join(format!("{key}.store"));
        let shard = usize::from(key.get()) % KEY_LOCK_SHARDS;
        let lock_start = Instant::now();
        let _key_guard = self.key_locks[shard]
            .lock()
            .map_err(|_| failure("lock poisoned"))?;
        self.stats
            .record_lock_wait(lock_start.elapsed().as_nanos() as u64);
        context.check_control()?;
        let raw = Self::read_raw(&path, key)?;
        context.check_control()?;
        match (request.expected, request.value) {
            (None, None) => {
                let data = match raw.as_deref() {
                    Some(bytes) => {
                        let _: Record<'_> = serde_json::from_slice(bytes).map_err(failure)?;
                        bytes
                    }
                    None => EMPTY_RECORD_JSON,
                };
                self.stats.reads.fetch_add(1, Ordering::Relaxed);
                context.respond(data)
            }
            (Some(expected), Some(value)) => {
                let mut current: Record<'_> = match raw.as_deref() {
                    Some(bytes) => serde_json::from_slice(bytes).map_err(failure)?,
                    None => Record::default(),
                };
                if current.revision != expected {
                    return Err(failure("revision conflict"));
                }
                current.value = Some(value);
                current.revision = expected
                    .checked_add(1)
                    .ok_or_else(|| failure("revision exhausted"))?;
                let mut output = Vec::new();
                output
                    .try_reserve_exact((value.get().len() + 32).min(MAX_BYTES))
                    .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
                let mut writer = BoundedVecWriter {
                    buf: &mut output,
                    limit: MAX_BYTES,
                };
                serde_json::to_writer(&mut writer, &current)
                    .map_err(|_| HostcallError::PayloadTooLarge)?;
                let reply = context.respond(b"ok")?;
                let persist_start = Instant::now();
                self.replace(context, &path, key, &output)?;
                self.stats
                    .record_persist(persist_start.elapsed().as_nanos() as u64);
                self.stats.writes.fetch_add(1, Ordering::Relaxed);
                Ok(reply)
            }
            _ => Err(failure("expected a read or a conditional replace")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CancellationToken, ResourceAccount};
    use std::time::{Duration, Instant};

    struct Directory(PathBuf);

    impl Drop for Directory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn fixture(name: &str) -> (Directory, ResourceAccount) {
        let root = std::env::temp_dir().join(format!("wings-store-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let limits = Resources {
            bytes: 1 << 20,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let process = runtime.tenant(limits).unwrap().process(limits).unwrap();
        (Directory(root), process)
    }

    fn call(
        store: &StoreCapability,
        account: &ResourceAccount,
        payload: &str,
    ) -> Result<String, HostcallError> {
        let context = HostcallContext {
            account,
            cancellation: &CancellationToken::default(),
            max_response_bytes: MAX_BYTES,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        let reply = store.execute(&context, payload.as_bytes())?;
        Ok(std::str::from_utf8(reply.as_slice()).unwrap().to_owned())
    }

    #[test]
    fn conditional_replace_survives_reopen_and_supports_caller_journal_format() {
        let (dir, account) = fixture("replace");
        let store = StoreCapability::open(&dir.0).unwrap();
        assert!(StoreCapability::open(&dir.0).is_err());
        let read = r#"{"key":1}"#;
        assert_eq!(
            call(&store, &account, read).unwrap(),
            r#"{"revision":0,"value":null}"#
        );
        let first = r#"{"key":1,"expected":0,"value":{"snapshot":null,"events":[{"z":1,"a":2}]}}"#;
        assert_eq!(call(&store, &account, first).unwrap(), "ok");
        assert!(call(&store, &account, first).is_err());
        assert_eq!(
            call(&store, &account, read).unwrap(),
            r#"{"revision":1,"value":{"snapshot":null,"events":[{"z":1,"a":2}]}}"#
        );
        call(
            &store,
            &account,
            r#"{"key":1,"expected":1,"value":{"snapshot":{"count":1},"events":[2]}}"#,
        )
        .unwrap();
        drop(store);
        fs::write(dir.0.join(TEMP_FILE), b"partial").unwrap();
        let store = StoreCapability::open(&dir.0).unwrap();
        call(
            &store,
            &account,
            r#"{"key":1,"expected":2,"value":{"snapshot":{"count":1},"events":[2,3]}}"#,
        )
        .unwrap();
        assert_eq!(
            call(&store, &account, read).unwrap(),
            r#"{"revision":3,"value":{"snapshot":{"count":1},"events":[2,3]}}"#
        );
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn concurrent_writers_resolve_conflicts_and_refund_resources() {
        let (dir, account) = fixture("concurrent");
        let store = StoreCapability::open(&dir.0).unwrap();
        let barrier = std::sync::Barrier::new(4);
        let results: Vec<_> = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for id in 0..4 {
                let store = &store;
                let account = &account;
                let barrier = &barrier;
                handles.push(scope.spawn(move || {
                    barrier.wait();
                    call(
                        store,
                        account,
                        &format!(r#"{{"key":7,"expected":0,"value":{{"writer":{id}}}}}"#),
                    )
                }));
            }
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        let ok_count = results.iter().filter(|res| res.is_ok()).count();
        let conflict_count = results
            .iter()
            .filter(|res| {
                matches!(
                    res,
                    Err(HostcallError::ExecutionFailed(msg)) if msg.contains("revision conflict")
                )
            })
            .count();
        assert_eq!(ok_count, 1);
        assert_eq!(conflict_count, 3);
        let reloaded = call(&store, &account, r#"{"key":7}"#).unwrap();
        assert!(reloaded.starts_with(r#"{"revision":1,"value":{"writer":"#));
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn concurrent_distinct_keys_preserve_revisions_and_record_stats() {
        let (dir, account) = fixture("distinct-keys");
        let store = StoreCapability::open(&dir.0).unwrap();
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for tid in 0..4u16 {
                let store = &store;
                let account = &account;
                let barrier = &barrier;
                handles.push(scope.spawn(move || {
                    let key = tid + 1;
                    barrier.wait();
                    for rev in 0..3u64 {
                        let payload = format!(
                            r#"{{"key":{key},"expected":{rev},"value":{{"k":{key},"r":{rev}}}}}"#
                        );
                        assert_eq!(call(store, account, &payload).unwrap(), "ok");
                    }
                }));
            }
            for h in handles {
                h.join().unwrap();
            }
        });
        for key in 1..=4u16 {
            let got = call(&store, &account, &format!(r#"{{"key":{key}}}"#)).unwrap();
            assert!(got.contains(r#""revision":3"#), "unexpected {got}");
        }
        let stats = store.stats();
        assert_eq!(stats.writes, 12);
        assert_eq!(stats.reads, 4);
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn rejects_bad_keys_oversize_corruption_and_control_without_modifying_value() {
        let (dir, account) = fixture("reject");
        let store = StoreCapability::open(&dir.0).unwrap();
        let run = |payload: &str| call(&store, &account, payload);
        for bad in [
            r#"{"key":0}"#,
            r#"{"key":"../x"}"#,
            r#"{"key":1,"value":42}"#,
            r#"{"key":1,"expected":0}"#,
            r#"{"key":1,"expected":0,"value":null}"#,
            r#"{"key":1,"expected":0,"event":42}"#,
        ] {
            assert!(run(bad).is_err(), "expected error for {bad}");
        }
        let large = "x".repeat(MAX_BYTES - 128);
        run(&format!(r#"{{"key":1,"expected":0,"value":"{large}"}}"#)).unwrap();
        let path = dir.0.join("1.store");
        let mut original = fs::read(&path).unwrap();
        let too_big = "x".repeat(MAX_BYTES);
        assert_eq!(
            run(&format!(r#"{{"key":1,"expected":1,"value":"{too_big}"}}"#)),
            Err(HostcallError::PayloadTooLarge)
        );
        assert_eq!(fs::read(&path).unwrap(), original);

        let cancelled = CancellationToken::default();
        cancelled.cancel();
        let cancelled_ctx = HostcallContext {
            account: &account,
            cancellation: &cancelled,
            max_response_bytes: MAX_BYTES,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        assert_eq!(
            store
                .execute(&cancelled_ctx, br#"{"key":1,"expected":1,"value":99}"#)
                .err(),
            Some(HostcallError::Cancelled)
        );
        let expired_token = CancellationToken::default();
        let expired_ctx = HostcallContext {
            account: &account,
            cancellation: &expired_token,
            max_response_bytes: MAX_BYTES,
            deadline: Instant::now() - Duration::from_secs(1),
        };
        assert_eq!(
            store
                .execute(&expired_ctx, br#"{"key":1,"expected":1,"value":99}"#)
                .err(),
            Some(HostcallError::Timeout)
        );
        assert_eq!(fs::read(&path).unwrap(), original);

        let tiny_limits = Resources {
            bytes: 1024,
            ..Resources::default()
        };
        let tiny = ResourceAccount::runtime(tiny_limits)
            .tenant(tiny_limits)
            .unwrap()
            .process(tiny_limits)
            .unwrap();
        assert!(matches!(
            call(&store, &tiny, r#"{"key":1,"expected":1,"value":1}"#),
            Err(HostcallError::ResourceExhausted(_))
        ));
        assert_eq!(tiny.used(), Resources::default());
        assert_eq!(fs::read(&path).unwrap(), original);

        original[0] ^= 1;
        fs::write(&path, &original).unwrap();
        assert!(run(r#"{"key":1}"#).is_err());
        assert!(run(r#"{"key":1,"expected":0,"value":42}"#).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn scratch_reservation_boundary_covers_read_allocation_and_refunds() {
        let (dir, account) = fixture("scratch-boundary");
        let store = StoreCapability::open(&dir.0).unwrap();
        let value = "x".repeat(512);
        assert_eq!(
            call(
                &store,
                &account,
                &format!(r#"{{"key":1,"expected":0,"value":"{value}"}}"#)
            )
            .unwrap(),
            "ok"
        );
        let out = call(&store, &account, r#"{"key":1}"#).unwrap();
        let data_len = out.len() as u64;
        assert_eq!(account.used(), Resources::default());

        let tight_limits = Resources {
            bytes: SCRATCH_BYTES as u64 + data_len,
            ..Resources::default()
        };
        let tight = ResourceAccount::runtime(tight_limits)
            .tenant(tight_limits)
            .unwrap()
            .process(tight_limits)
            .unwrap();
        assert_eq!(call(&store, &tight, r#"{"key":1}"#).unwrap(), out);
        assert_eq!(tight.used(), Resources::default());

        let below_limits = Resources {
            bytes: SCRATCH_BYTES as u64 + data_len - 1,
            ..Resources::default()
        };
        let below = ResourceAccount::runtime(below_limits)
            .tenant(below_limits)
            .unwrap()
            .process(below_limits)
            .unwrap();
        assert!(matches!(
            call(&store, &below, r#"{"key":1}"#),
            Err(HostcallError::ResourceExhausted(_))
        ));
        assert_eq!(below.used(), Resources::default());

        let write_limits = Resources {
            bytes: SCRATCH_BYTES as u64 + 2,
            ..Resources::default()
        };
        let write_account = ResourceAccount::runtime(write_limits)
            .tenant(write_limits)
            .unwrap()
            .process(write_limits)
            .unwrap();
        assert_eq!(
            call(
                &store,
                &write_account,
                r#"{"key":2,"expected":0,"value":1}"#
            )
            .unwrap(),
            "ok"
        );
        assert_eq!(write_account.used(), Resources::default());

        let token = CancellationToken::default();
        token.cancel();
        let context = HostcallContext {
            account: &tight,
            cancellation: &token,
            max_response_bytes: MAX_BYTES,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        assert_eq!(
            store.execute(&context, br#"{"key":1}"#).err(),
            Some(HostcallError::Cancelled)
        );
        assert_eq!(tight.used(), Resources::default());
    }
}
