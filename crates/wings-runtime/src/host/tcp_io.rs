use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio_rustls::TlsConnector;

use crate::heap::SharedBytes;
use crate::host::async_driver::{
    AsyncCompletion, AsyncDriver, ConnectionSet, NetworkCompletion, NetworkDriver, NetworkRequest,
};
use crate::host::io_buf::{
    DEFAULT_MAX_INFLIGHT_WRITE_BYTES, InflightWriteGuard, InflightWriteLimiter, IoBuf, IoBufLimits,
};
use crate::{HostcallError, HostcallResponse, Reservation, ResourceAccount, Resources};

pub const TCP_IO_CAPABILITY: &str = "io.tcp";
const LANES: u8 = 16;
const READ: u8 = 0;
const CONNECT: u8 = 1;
const REUSE: u8 = 2;
const CLOSE: u8 = 3;
const TLS_CONNECT: u8 = 4;
const TLS_REUSE: u8 = 5;
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const READ_CHUNK: usize = 16_384;

mod policy;
pub use policy::OutboundTcpPolicy;
#[cfg(test)]
mod tests;
mod transport;
mod wire;
use transport::Transport;
use wire::TcpOperation;

struct Network {
    tls: OnceLock<Result<TlsConnector, String>>,
    handle: OnceLock<tokio::runtime::Handle>,
    closed: AtomicBool,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    sockets: Arc<Semaphore>,
    inflight_writes: Arc<InflightWriteLimiter>,
    policy: OnceLock<OutboundTcpPolicy>,
    policy_denied: AtomicU64,
}

impl Network {
    fn runtime_handle(&self, io_workers: usize) -> Result<tokio::runtime::Handle, HostcallError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(HostcallError::Cancelled);
        }
        if let Some(handle) = self.handle.get() {
            return Ok(handle.clone());
        }
        let mut runtime = self.runtime.lock().unwrap_or_else(|err| err.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return Err(HostcallError::Cancelled);
        }
        if runtime.is_none() {
            let built = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(io_workers)
                .thread_stack_size(2 << 20)
                .max_blocking_threads(4)
                .thread_name("wings-net")
                .enable_io()
                .enable_time()
                .build()
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            let _ = self.handle.set(built.handle().clone());
            *runtime = Some(built);
        }
        runtime
            .as_ref()
            .ok_or(HostcallError::Cancelled)
            .map(|rt| rt.handle().clone())
    }
}

pub(crate) fn network(limit: usize) -> Box<dyn NetworkDriver> {
    Box::new(Arc::new(Network {
        tls: OnceLock::new(),
        handle: OnceLock::new(),
        closed: AtomicBool::new(false),
        runtime: Mutex::new(None),
        sockets: Arc::new(Semaphore::new(limit)),
        inflight_writes: InflightWriteLimiter::new(DEFAULT_MAX_INFLIGHT_WRITE_BYTES),
        policy: OnceLock::new(),
        policy_denied: AtomicU64::new(0),
    }))
}

impl NetworkDriver for Arc<Network> {
    fn bind(&self) -> Arc<dyn ConnectionSet> {
        let policy = self.policy.get().cloned().unwrap_or_default();
        Arc::new(Sessions {
            slots: Mutex::default(),
            network: self.clone(),
            policy,
            sweeper: Mutex::default(),
        })
    }

    fn bind_with_policy(&self, policy: OutboundTcpPolicy) -> Arc<dyn ConnectionSet> {
        Arc::new(Sessions {
            slots: Mutex::default(),
            network: self.clone(),
            policy,
            sweeper: Mutex::default(),
        })
    }

    fn set_outbound_policy(&self, policy: OutboundTcpPolicy) -> Result<(), String> {
        self.policy
            .set(policy)
            .map_err(|_| "outbound TCP policy is already configured and cannot be changed".into())
    }

    fn outbound_policy(&self) -> Option<OutboundTcpPolicy> {
        self.policy.get().cloned()
    }

    fn policy_denied_count(&self) -> u64 {
        self.policy_denied.load(Ordering::Relaxed)
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::Release);
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if let Some(runtime) = runtime {
            runtime.shutdown_timeout(Duration::from_secs(1));
        }
    }
}

pub(crate) struct Sessions {
    slots: Mutex<BTreeMap<u8, Slot>>,
    network: Arc<Network>,
    policy: OutboundTcpPolicy,
    /// Shared per-`Sessions` idle reaper task handle: spawned at most once
    /// while any lane holds an idle connection, instead of spawning and
    /// aborting a dedicated 30s timer task on every single exchange.
    sweeper: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Drop for Sessions {
    fn drop(&mut self) {
        if let Some(handle) = self
            .sweeper
            .get_mut()
            .unwrap_or_else(|err| err.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

impl Sessions {
    fn ensure_sweeper(self: &Arc<Self>) {
        let mut sweeper = self.sweeper.lock().unwrap_or_else(|err| err.into_inner());
        if sweeper.as_ref().is_some_and(|h| !h.is_finished()) {
            return;
        }
        let owner = Arc::downgrade(self);
        let handle = tokio::spawn(async move {
            loop {
                let next_expiry = {
                    let Some(owner) = owner.upgrade() else {
                        return;
                    };
                    let mut slots = owner.slots.lock().unwrap_or_else(|err| err.into_inner());
                    let now = Instant::now();
                    let mut earliest: Option<Instant> = None;
                    slots.retain(|_, slot| {
                        let Some(idle) = slot.idle.as_ref() else {
                            return true;
                        };
                        let deadline = idle.last_read + IDLE_TIMEOUT;
                        if now >= deadline {
                            return false;
                        }
                        earliest = Some(match earliest {
                            Some(cur) => cur.min(deadline),
                            None => deadline,
                        });
                        true
                    });
                    earliest
                };
                match next_expiry {
                    Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                    None => return,
                }
            }
        })
        .abort_handle();
        *sweeper = Some(handle);
    }
}

impl ConnectionSet for Sessions {
    fn prepare(
        self: Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
    ) -> Result<Arc<dyn NetworkRequest>, HostcallError> {
        Ok(self.request(account, payload)?)
    }
}

impl std::fmt::Debug for Sessions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("TcpSessions")
    }
}

struct Connection {
    stream: Transport,
    endpoint: String,
    last_read: Instant,
    _permit: OwnedSemaphorePermit,
    _charge: Reservation,
}

struct Slot {
    signal: Arc<Notify>,
    idle: Option<Connection>,
}

pub(crate) struct Request {
    sessions: Arc<Sessions>,
    lane: u8,
    signal: Arc<Notify>,
    _charge: Reservation,
}

pub(crate) struct Job {
    request: Arc<Request>,
    connection: Option<Connection>,
    account: ResourceAccount,
    operation: TcpOperation,
    write_buf: Option<IoBuf>,
    inflight_write: Option<InflightWriteGuard>,
    deadline: Instant,
    limit: usize,
    sockets: Arc<Semaphore>,
    _charge: Reservation,
}

fn failed(message: impl ToString) -> HostcallError {
    HostcallError::ExecutionFailed(message.to_string())
}

fn reserve(account: &ResourceAccount, bytes: usize) -> Result<Reservation, HostcallError> {
    account
        .reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })
        .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))
}

impl Sessions {
    pub(crate) fn request(
        self: &Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
    ) -> Result<Arc<Request>, HostcallError> {
        let [lane, operation, rest @ ..] = payload else {
            return Err(failed("missing TCP operation"));
        };
        if *lane >= LANES
            || !matches!(
                *operation,
                READ | CONNECT | REUSE | CLOSE | TLS_CONNECT | TLS_REUSE
            )
            || (matches!(*operation, READ | CLOSE) && !rest.is_empty())
        {
            return Err(failed("invalid TCP lane or operation"));
        }
        let charge = reserve(account, 256)?;
        Ok(Arc::new(Request {
            sessions: self.clone(),
            lane: *lane,
            signal: Arc::new(Notify::new()),
            _charge: charge,
        }))
    }
}

impl NetworkRequest for Request {
    fn cancel(&self) {
        self.signal.notify_one();
        self.remove(false);
    }

    fn submit(
        self: Arc<Self>,
        driver: &AsyncDriver,
        account: &ResourceAccount,
        deadline: Instant,
        limit: usize,
        payload: &[u8],
        callback: AsyncCompletion,
    ) -> Result<u64, HostcallError> {
        self.submit_shared(driver, account, deadline, limit, payload, None, callback)
    }

    fn submit_shared(
        self: Arc<Self>,
        driver: &AsyncDriver,
        account: &ResourceAccount,
        deadline: Instant,
        limit: usize,
        payload: &[u8],
        shared: Option<SharedBytes>,
        callback: AsyncCompletion,
    ) -> Result<u64, HostcallError> {
        let network = self.sessions.network.clone();
        let (id, inflight) = driver.admit_network()?;
        let handle = network.runtime_handle(driver.io_workers())?;
        let mut job = self.start_with_shared(
            account,
            payload,
            shared,
            deadline,
            limit,
            network.sockets.clone(),
        )?;
        let mut completion = NetworkCompletion {
            id,
            callback: Some(callback),
        };
        handle.spawn(async move {
            let outcome = job.run().await;
            drop(job);
            drop(inflight);
            completion.finish(outcome);
        });
        Ok(id)
    }
}

impl Request {
    fn remove(&self, busy_only: bool) {
        let mut slots = self
            .sessions
            .slots
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if slots.get(&self.lane).is_some_and(|slot| {
            Arc::ptr_eq(&slot.signal, &self.signal) && (!busy_only || slot.idle.is_none())
        }) {
            slots.remove(&self.lane);
        }
    }

    #[cfg(test)]
    pub(crate) fn start(
        self: Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
        deadline: Instant,
        limit: usize,
        sockets: Arc<Semaphore>,
    ) -> Result<Job, HostcallError> {
        self.start_with_shared(account, payload, None, deadline, limit, sockets)
    }

    pub(crate) fn start_with_shared(
        self: Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
        shared: Option<SharedBytes>,
        deadline: Instant,
        limit: usize,
        sockets: Arc<Semaphore>,
    ) -> Result<Job, HostcallError> {
        if limit == 0 {
            return Err(HostcallError::PayloadTooLarge);
        }
        let (operation, write_buf) = wire::parse_wire_operation(account, payload, shared)?;
        self.start_prepared(account, operation, write_buf, deadline, limit, sockets)
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start_segmented(
        self: Arc<Self>,
        account: &ResourceAccount,
        endpoint: String,
        secure: bool,
        reuse: bool,
        write_buf: IoBuf,
        deadline: Instant,
        limit: usize,
        sockets: Arc<Semaphore>,
    ) -> Result<Job, HostcallError> {
        if limit == 0 {
            return Err(HostcallError::PayloadTooLarge);
        }
        self.start_prepared(
            account,
            TcpOperation::Write {
                endpoint,
                secure,
                reuse,
            },
            (!write_buf.is_empty()).then_some(write_buf),
            deadline,
            limit,
            sockets,
        )
    }

    fn start_prepared(
        self: Arc<Self>,
        account: &ResourceAccount,
        operation: TcpOperation,
        write_buf: Option<IoBuf>,
        deadline: Instant,
        limit: usize,
        sockets: Arc<Semaphore>,
    ) -> Result<Job, HostcallError> {
        let inflight_write = match &write_buf {
            Some(buf) => Some(
                self.sessions
                    .network
                    .inflight_writes
                    .try_acquire(buf.inflight_bytes())?,
            ),
            None => None,
        };
        let endpoint_bytes = match &operation {
            TcpOperation::Write { endpoint, .. } => endpoint.capacity(),
            _ => 0,
        };
        let charge = reserve(account, endpoint_bytes + 2048)?;
        let connection = {
            let mut slots = self
                .sessions
                .slots
                .lock()
                .unwrap_or_else(|err| err.into_inner());
            if slots
                .get(&self.lane)
                .is_some_and(|slot| slot.idle.is_none())
            {
                return Err(failed("TCP lane busy"));
            }
            slots
                .insert(
                    self.lane,
                    Slot {
                        signal: self.signal.clone(),
                        idle: None,
                    },
                )
                .and_then(|mut slot| slot.idle.take())
        };
        Ok(Job {
            request: self,
            connection,
            account: account.clone(),
            operation,
            write_buf,
            inflight_write,
            deadline,
            limit,
            sockets,
            _charge: charge,
        })
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.write_buf = None;
        self.inflight_write = None;
        self.request.remove(true);
    }
}

impl Job {
    pub(crate) async fn run(&mut self) -> Result<HostcallResponse, HostcallError> {
        if Instant::now() >= self.deadline {
            return Err(HostcallError::Timeout);
        }
        let signal = self.request.signal.clone();
        tokio::select! {
            biased;
            _ = signal.notified() => Err(HostcallError::Cancelled),
            _ = tokio::time::sleep_until(self.deadline.into()) => Err(HostcallError::Timeout),
            result = self.exchange() => result,
        }
    }

    async fn exchange(&mut self) -> Result<HostcallResponse, HostcallError> {
        let mut connection = match &self.operation {
            TcpOperation::Close => {
                self.write_buf = None;
                self.inflight_write = None;
                return HostcallResponse::from_bytes(&self.account, self.limit, &[]);
            }
            TcpOperation::Read => self
                .connection
                .take()
                .ok_or_else(|| failed("TCP lane closed"))?,
            TcpOperation::Write {
                endpoint,
                secure,
                reuse,
            } => {
                let secure = *secure;
                let reuse = *reuse;
                let mut idle = self.connection.take().filter(|connection| {
                    reuse
                        && connection.endpoint == *endpoint
                        && connection.stream.secure() == secure
                        && connection.last_read.elapsed() < IDLE_TIMEOUT
                });
                if let Some(connection) = &mut idle
                    && !connection.stream.quiet().await
                {
                    idle = None;
                }
                let mut connection = match idle {
                    Some(connection) => connection,
                    None => {
                        let permit = self.sockets.clone().try_acquire_owned().map_err(|_| {
                            HostcallError::ResourceExhausted("TCP connection limit".into())
                        })?;
                        let charge = reserve(&self.account, if secure { 256 << 10 } else { 4096 })?;
                        let stream = Transport::open(
                            endpoint,
                            secure,
                            &self.request.sessions.network.tls,
                            &self.request.sessions.policy,
                            &self.request.sessions.network.policy_denied,
                        )
                        .await?;
                        Connection {
                            stream,
                            endpoint: endpoint.clone(),
                            last_read: Instant::now(),
                            _permit: permit,
                            _charge: charge,
                        }
                    }
                };
                if let Some(buf) = self.write_buf.take() {
                    let _inflight = self.inflight_write.take();
                    connection.stream.send_buf(&buf).await.map_err(failed)?;
                }
                connection
            }
        };
        {
            let limit = self.limit.min(READ_CHUNK);
            let mut buffer_charge = reserve(&self.account, limit)?;
            let mut buffer = Vec::new();
            buffer
                .try_reserve_exact(limit)
                .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
            let capacity = buffer.capacity();
            if capacity > limit {
                buffer_charge.merge(reserve(&self.account, capacity - limit)?);
            }
            buffer.resize(limit, 0);
            let length = connection
                .stream
                .read(&mut buffer[..limit])
                .await
                .map_err(failed)?;
            buffer.truncate(length);
            let response = HostcallResponse::from_reserved_vec(self.limit, buffer, buffer_charge)?;
            if length != 0 {
                connection.last_read = Instant::now();
                {
                    let mut slots = self
                        .request
                        .sessions
                        .slots
                        .lock()
                        .unwrap_or_else(|err| err.into_inner());
                    let slot = slots
                        .get_mut(&self.request.lane)
                        .filter(|slot| Arc::ptr_eq(&slot.signal, &self.request.signal))
                        .ok_or(HostcallError::Cancelled)?;
                    slot.idle = Some(connection);
                }
                self.request.sessions.ensure_sweeper();
            }
            Ok(response)
        }
    }
}
