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

pub const JOURNAL_CAPABILITY: &str = "io.journal";
const MAX_EVENTS: usize = 32;
const MAX_BYTES: usize = MAX_HOSTCALL_PAYLOAD_BYTES;
const TEMP_FILE: &str = ".wings-journal.tmp";

pub struct JournalCapability {
    root: PathBuf,
    directory: Mutex<File>,
    _lock: File,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request<'data> {
    stream: NonZeroU16,
    expected: Option<u64>,
    #[serde(borrow)]
    snapshot: Option<&'data RawValue>,
    #[serde(borrow)]
    event: Option<&'data RawValue>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal<'data> {
    revision: u64,
    #[serde(borrow)]
    snapshot: Option<&'data RawValue>,
    #[serde(borrow)]
    events: Vec<&'data RawValue>,
}

fn failure(error: impl std::fmt::Display) -> HostcallError {
    HostcallError::ExecutionFailed(format!("io.journal: {error}"))
}

fn checksum(stream: NonZeroU16, data: &[u8]) -> [u8; 8] {
    fnv1a_update(fnv1a_update(FNV_OFFSET, &stream.get().to_le_bytes()), data).to_le_bytes()
}

impl JournalCapability {
    pub fn open(root: &Path) -> io::Result<Self> {
        let root = root.canonicalize()?;
        let directory = File::open(&root)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(root.join(".wings-journal.lock"))?;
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
        stream: NonZeroU16,
        buffer: &'data mut [u8],
    ) -> Result<Journal<'data>, HostcallError> {
        let mut file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)
        {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Journal::default()),
            result => result.map_err(failure)?,
        };
        let metadata = file.metadata().map_err(failure)?;
        if !metadata.is_file() || !(9..=MAX_BYTES as u64 + 8).contains(&metadata.len()) {
            return Err(failure("invalid journal file"));
        }
        let mut digest = [0; 8];
        let data = &mut buffer[..metadata.len() as usize - 8];
        file.read_exact(&mut digest).map_err(failure)?;
        file.read_exact(data).map_err(failure)?;
        if digest != checksum(stream, data) {
            return Err(failure("checksum mismatch"));
        }
        serde_json::from_slice(data).map_err(failure)
    }

    fn replace(
        &self,
        context: &HostcallContext<'_>,
        directory: &File,
        path: &Path,
        stream: NonZeroU16,
        data: &[u8],
    ) -> Result<(), HostcallError> {
        let temp = self.root.join(TEMP_FILE);
        if let Err(error) = fs::remove_file(&temp) {
            if error.kind() != io::ErrorKind::NotFound {
                return Err(failure(error));
            }
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(failure)?;
        file.write_all(&checksum(stream, data)).map_err(failure)?;
        file.write_all(data).map_err(failure)?;
        file.sync_all().map_err(failure)?;
        context.check_control()?;
        fs::rename(temp, path).map_err(failure)?;
        directory.sync_all().map_err(failure)
    }
}

impl AsyncHostCapability for JournalCapability {
    fn name(&self) -> &str {
        JOURNAL_CAPABILITY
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
        let stream = request.stream;
        let path = self.root.join(format!("{stream}.journal"));
        let directory = self
            .directory
            .lock()
            .map_err(|_| failure("lock poisoned"))?;
        context.check_control()?;
        let mut input = vec![0; MAX_BYTES];
        let mut journal = Self::read(&path, stream, &mut input)?;
        context.check_control()?;
        let writing = match (request.expected, request.event) {
            (None, None) if request.snapshot.is_none() => false,
            (Some(expected), Some(event)) => {
                if journal.revision != expected {
                    return Err(failure("revision conflict"));
                }
                if let Some(snapshot) = request.snapshot {
                    journal.snapshot = Some(snapshot);
                    journal.events.clear();
                }
                if journal.events.len() >= MAX_EVENTS {
                    return Err(failure("snapshot required"));
                }
                journal.events.push(event);
                journal.revision = expected
                    .checked_add(1)
                    .ok_or_else(|| failure("revision exhausted"))?;
                true
            }
            _ => return Err(failure("expected a read or a conditional append")),
        };
        let mut output = vec![0; MAX_BYTES];
        let mut writer = Cursor::new(output.as_mut_slice());
        serde_json::to_writer(&mut writer, &journal).map_err(|_| HostcallError::PayloadTooLarge)?;
        let size = writer.position() as usize;
        let data = &output[..size];
        if !writing {
            return context.respond(data);
        }
        let reply = context.respond(b"ok")?;
        self.replace(context, &directory, &path, stream, data)?;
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
            std::env::temp_dir().join(format!("wings-journal-{name}-{}", std::process::id()));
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
        store: &JournalCapability,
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
    fn compaction_and_conditional_append_survive_reopen() {
        let (dir, account) = fixture("append");
        let store = JournalCapability::open(&dir.0).unwrap();
        assert!(JournalCapability::open(&dir.0).is_err());
        let read = r#"{"stream":1}"#;
        assert_eq!(
            call(&store, &account, read).unwrap(),
            r#"{"revision":0,"snapshot":null,"events":[]}"#
        );
        let first = r#"{"stream":1,"expected":0,"event":{"z":1,"a":2}}"#;
        assert_eq!(call(&store, &account, first).unwrap(), "ok");
        assert!(call(&store, &account, first).is_err());
        assert_eq!(
            call(&store, &account, read).unwrap(),
            r#"{"revision":1,"snapshot":null,"events":[{"z":1,"a":2}]}"#
        );
        call(
            &store,
            &account,
            r#"{"stream":1,"expected":1,"snapshot":{"count":1},"event":2}"#,
        )
        .unwrap();
        drop(store);
        fs::write(dir.0.join(TEMP_FILE), b"partial").unwrap();
        let store = JournalCapability::open(&dir.0).unwrap();
        call(&store, &account, r#"{"stream":1,"expected":2,"event":3}"#).unwrap();
        assert_eq!(
            call(&store, &account, read).unwrap(),
            r#"{"revision":3,"snapshot":{"count":1},"events":[2,3]}"#
        );
        assert_eq!(account.used(), Resources::default());
    }

    #[test]
    fn rejects_bad_streams_oversize_and_corruption_without_resetting() {
        let (dir, account) = fixture("reject");
        let store = JournalCapability::open(&dir.0).unwrap();
        let run = |payload: &str| call(&store, &account, payload);
        for bad in [
            r#"{"stream":0}"#,
            r#"{"stream":"../x"}"#,
            r#"{"stream":1,"event":42}"#,
            r#"{"stream":1,"expected":0}"#,
        ] {
            assert!(run(bad).is_err());
        }
        let large = "x".repeat(MAX_BYTES / 2);
        run(&format!(r#"{{"stream":1,"expected":0,"event":"{large}"}}"#)).unwrap();
        let path = dir.0.join("1.journal");
        let mut original = fs::read(&path).unwrap();
        assert_eq!(
            run(&format!(r#"{{"stream":1,"expected":1,"event":"{large}"}}"#)),
            Err(HostcallError::PayloadTooLarge)
        );
        assert_eq!(fs::read(&path).unwrap(), original);
        original[0] ^= 1;
        fs::write(&path, &original).unwrap();
        assert!(run(r#"{"stream":1}"#).is_err());
        assert!(run(r#"{"stream":1,"expected":0,"event":42}"#).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        assert_eq!(account.used(), Resources::default());
    }
}
