use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::Duration;

use crate::{
    AsyncHostCapability, CancellationToken, HostcallContext, HostcallError, HostcallResponse,
    Reservation, Resources,
};

const MAX_PORTS: usize = 32;
const SESSION_BYTES: u64 = 2 << 20;
const POLL: Duration = Duration::from_millis(10);

#[cfg(test)]
mod tests;

struct Lease {
    active: Arc<AtomicUsize>,
    _charge: Reservation,
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

struct Process {
    child: Child,
    _lease: Lease,
}

struct SharedReaper {
    sender: mpsc::Sender<Process>,
    #[cfg(test)]
    exited: Arc<std::sync::atomic::AtomicBool>,
}

static REAPER: Mutex<Option<Weak<SharedReaper>>> = Mutex::new(None);
#[cfg(test)]
pub(crate) static PORT_REAPER_TEST_LOCK: std::sync::RwLock<()> = std::sync::RwLock::new(());

fn acquire_reaper() -> Result<Arc<SharedReaper>, HostcallError> {
    let mut guard = REAPER.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(existing) = guard.as_ref().and_then(Weak::upgrade) {
        return Ok(existing);
    }
    let (sender, receiver) = mpsc::channel::<Process>();
    #[cfg(test)]
    let exited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    #[cfg(test)]
    let exited_thread = Arc::clone(&exited);
    std::thread::Builder::new()
        .name("wings-port-reaper".into())
        .spawn(move || {
            #[cfg(test)]
            struct ExitFlag(Arc<std::sync::atomic::AtomicBool>);
            #[cfg(test)]
            impl Drop for ExitFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::Release);
                }
            }
            #[cfg(test)]
            let _flag = ExitFlag(exited_thread);
            for mut process in receiver {
                let _ = process.child.wait();
            }
        })
        .map_err(failed)?;
    let shared = Arc::new(SharedReaper {
        sender,
        #[cfg(test)]
        exited,
    });
    *guard = Some(Arc::downgrade(&shared));
    Ok(shared)
}

#[derive(Clone)]
pub(crate) struct PortConfig {
    factory: fn(PortConfig) -> Binding,
    pub(crate) name: String,
    program: PathBuf,
    args: Vec<String>,
    active: Arc<AtomicUsize>,
    reaper: Arc<Mutex<Option<Arc<SharedReaper>>>>,
}

impl PortConfig {
    pub(crate) fn bind(&self) -> Binding {
        (self.factory)(self.clone())
    }

    pub(crate) fn new(spec: &str, directory: Option<&Path>) -> Result<Self, String> {
        let (name, value) = spec.split_once('=').unwrap_or((spec, ""));
        let (program, args) = if let Some(alias) = name.strip_prefix("native.") {
            if alias.is_empty()
                || alias.len() > 120
                || !alias
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            {
                return Err("expected --native <alias>[=<config>]".into());
            }
            let program = match directory {
                Some(root) => root.join("native-port"),
                None => std::env::current_exe().map_err(|err| err.to_string())?,
            };
            (
                program,
                vec!["--wings-native-port".into(), alias.into(), value.into()],
            )
        } else {
            if !name.strip_prefix("port.").is_some_and(|alias| {
                !alias.is_empty()
                    && alias.len() <= 123
                    && alias
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            }) || !Path::new(value).is_absolute()
            {
                return Err("expected --port <name>=<absolute-executable>".into());
            }
            (PathBuf::from(value), Vec::new())
        };
        if !program.is_file() {
            return Err(format!("missing port executable: {}", program.display()));
        }
        Ok(Self {
            factory: |config| {
                let session = Arc::new(Port::new(config));
                Binding {
                    handler: session.clone(),
                    session,
                }
            },
            name: name.into(),
            program,
            args,
            active: Arc::new(AtomicUsize::new(0)),
            reaper: Arc::new(Mutex::new(None)),
        })
    }

    fn ensure_reaper(&self) -> Result<Arc<SharedReaper>, HostcallError> {
        let mut slot = self.reaper.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(existing) = slot.as_ref() {
            return Ok(Arc::clone(existing));
        }
        let shared = acquire_reaper()?;
        *slot = Some(Arc::clone(&shared));
        Ok(shared)
    }

    fn start(&self, context: &HostcallContext<'_>) -> Result<Session, HostcallError> {
        let reaper = self.ensure_reaper()?;
        let charge = context
            .account
            .reserve(Resources {
                bytes: SESSION_BYTES,
                ..Resources::default()
            })
            .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
        if self.active.fetch_add(1, Ordering::AcqRel) >= MAX_PORTS {
            self.active.fetch_sub(1, Ordering::AcqRel);
            return Err(HostcallError::ResourceExhausted(
                "port process limit".into(),
            ));
        }
        let lease = Lease {
            active: self.active.clone(),
            _charge: charge,
        };
        let (socket, peer) = UnixStream::pair().map_err(failed)?;
        socket.set_read_timeout(Some(POLL)).map_err(failed)?;
        socket.set_write_timeout(Some(POLL)).map_err(failed)?;
        let input = OwnedFd::from(peer.try_clone().map_err(failed)?);
        let child = Command::new(&self.program)
            .args(&self.args)
            .env_clear()
            .stdin(input)
            .stdout(OwnedFd::from(peer))
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
        Ok(Session {
            socket,
            process: Some(Process {
                child,
                _lease: lease,
            }),
            reaper,
        })
    }
}

fn failed(error: io::Error) -> HostcallError {
    HostcallError::ExecutionFailed(error.to_string())
}

struct Session {
    socket: UnixStream,
    process: Option<Process>,
    reaper: Arc<SharedReaper>,
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut process) = self.process.take() {
            let _ = process.child.kill();
            if let Err(mut error) = self.reaper.sender.send(process) {
                let _ = error.0.child.wait();
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct Binding {
    pub(crate) session: Arc<Port>,
    pub(crate) handler: Arc<dyn AsyncHostCapability>,
}

impl std::fmt::Debug for Binding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.session.fmt(formatter)
    }
}

pub(crate) struct Port {
    config: PortConfig,
    busy: Mutex<()>,
    session: Mutex<Option<Session>>,
}

#[derive(Clone)]
pub(crate) struct PortRequest {
    pub(crate) token: CancellationToken,
    port: Arc<Port>,
}

impl PortRequest {
    pub(crate) fn cancel(&self) {
        self.token.cancel();
        let session = self
            .port
            .session
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        drop(session);
    }
}

impl std::fmt::Debug for Port {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("Port")
            .field(&self.config.name)
            .finish()
    }
}

impl Port {
    pub(crate) fn request(
        self: &Arc<Self>,
        account: &crate::ResourceAccount,
    ) -> Result<PortRequest, String> {
        Ok(PortRequest {
            token: CancellationToken::new_accounted(account)?,
            port: self.clone(),
        })
    }

    pub(crate) fn new(config: PortConfig) -> Self {
        Self {
            config,
            busy: Mutex::new(()),
            session: Mutex::new(None),
        }
    }
}

fn transfer(
    context: &HostcallContext<'_>,
    length: usize,
    mut operation: impl FnMut(usize) -> io::Result<usize>,
) -> Result<(), HostcallError> {
    let mut offset = 0;
    while offset < length {
        context.check_control()?;
        if CancellationToken::actor_cancellation(context.account).is_cancelled() {
            return Err(HostcallError::Cancelled);
        }
        match operation(offset) {
            Ok(0) => return Err(HostcallError::ExecutionFailed("port closed".into())),
            Ok(count) => offset += count,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::TimedOut
                        | io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => return Err(failed(err)),
        }
    }
    Ok(())
}

impl AsyncHostCapability for Port {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError> {
        let _busy = self
            .busy
            .try_lock()
            .map_err(|_| HostcallError::ExecutionFailed("port busy".into()))?;
        context.check_control()?;
        let idle = self
            .session
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        let mut session = match idle {
            Some(session) => session,
            None => self.config.start(context)?,
        };
        let socket = &mut session.socket;
        let mut header = (payload.len() as u32).to_be_bytes();
        transfer(context, 4, |offset| socket.write(&header[offset..]))?;
        transfer(context, payload.len(), |offset| {
            socket.write(&payload[offset..])
        })?;
        transfer(context, 4, |offset| socket.read(&mut header[offset..]))?;
        let len = u32::from_be_bytes(header) as usize;
        let result = HostcallResponse::read_bounded(context, len, |response| {
            transfer(context, len, |offset| socket.read(&mut response[offset..]))
        })?;
        let mut slot = self.session.lock().unwrap_or_else(|err| err.into_inner());
        context.check_control()?;
        *slot = Some(session);
        Ok(result)
    }
}
