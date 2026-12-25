use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Write};
use std::num::NonZeroU16;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::heap::map::{FNV_OFFSET, fnv1a_update};
use crate::hostcall::MAX_HOSTCALL_PAYLOAD_BYTES;
use crate::{AsyncHostCapability, HostcallContext, HostcallError, HostcallResponse, Resources};

pub const STORE_CAPABILITY: &str = "io.store";
const MAX_BYTES: usize = MAX_HOSTCALL_PAYLOAD_BYTES;
const TEMP_FILE: &str = ".wings-store.tmp";

pub struct StoreCapability {
    root: PathBuf,
    directory: Mutex<File>,
    _lock: File,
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

fn checksum(key: NonZeroU16, data: &[u8]) -> [u8; 8] {
    fnv1a_update(fnv1a_update(FNV_OFFSET, &key.get().to_le_bytes()), data).to_le_bytes()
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
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            root,
            directory: Mutex::new(directory),
            _lock: lock,
        })
    }

    fn read<'data>(
        path: &Path,
        key: NonZeroU16,
        buffer: &'data mut [u8],
    ) -> Result<Record<'data>, HostcallError> {
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Record::default()),
            result => result.map_err(failure)?,
        };
        let metadata = file.metadata().map_err(failure)?;
        if !metadata.is_file() || !(9..=MAX_BYTES as u64 + 8).contains(&metadata.len()) {
            return Err(failure("invalid store file"));
        }
        let mut digest = [0; 8];
        let data = &mut buffer[..metadata.len() as usize - 8];
        file.read_exact(&mut digest).map_err(failure)?;
        file.read_exact(data).map_err(failure)?;
        if digest != checksum(key, data) {
            return Err(failure("checksum mismatch"));
        }
        serde_json::from_slice(data).map_err(failure)
    }

    fn replace(
        &self,
        context: &HostcallContext<'_>,
        directory: &File,
        path: &Path,
        key: NonZeroU16,
        data: &[u8],
    ) -> Result<(), HostcallError> {
        let temp = self.root.join(TEMP_FILE);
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
        directory.sync_all().map_err(failure)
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
                bytes: (2 * MAX_BYTES + 16 * 1024) as u64,
                ..Resources::default()
            })
            .map_err(HostcallError::ResourceExhausted)?;
        let request: Request<'_> = serde_json::from_slice(payload).map_err(failure)?;
        let key = request.key;
        let path = self.root.join(format!("{key}.store"));
        let directory = self
            .directory
            .lock()
            .map_err(|_| failure("lock poisoned"))?;
        context.check_control()?;
        let mut input = vec![0; MAX_BYTES];
        let mut current = Self::read(&path, key, &mut input)?;
        context.check_control()?;
        let writing = match (request.expected, request.value) {
            (None, None) => false,
            (Some(expected), Some(value)) => {
                if current.revision != expected {
                    return Err(failure("revision conflict"));
                }
                current.value = Some(value);
                current.revision = expected
                    .checked_add(1)
                    .ok_or_else(|| failure("revision exhausted"))?;
                true
            }
            _ => return Err(failure("expected a read or a conditional replace")),
        };
        let mut output = vec![0; MAX_BYTES];
        let mut writer = Cursor::new(output.as_mut_slice());
        serde_json::to_writer(&mut writer, &current).map_err(|_| HostcallError::PayloadTooLarge)?;
        let size = writer.position() as usize;
        let data = &output[..size];
        if !writing {
            return context.respond(data);
        }
        let reply = context.respond(b"ok")?;
        self.replace(context, &directory, &path, key, data)?;
        Ok(reply)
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
        let root =
            std::env::temp_dir().join(format!("wings-store-{name}-{}", std::process::id()));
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
        let first =
            r#"{"key":1,"expected":0,"value":{"snapshot":null,"events":[{"z":1,"a":2}]}}"#;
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
            run(&format!(
                r#"{{"key":1,"expected":1,"value":"{too_big}"}}"#
            )),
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
}
