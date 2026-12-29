use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, Semaphore};

use crate::host::async_driver::{
    AsyncCompletion, AsyncDriver, ConnectionSet, EventSink, NetworkCompletion, NetworkDriver,
    NetworkRequest,
};
use crate::{HostcallError, HostcallResponse, Reservation, ResourceAccount, Resources};

pub const TCP_LISTEN_CAPABILITY: &str = "io.tcp.listen";

pub(super) const OP_BIND: u8 = 1;
pub(super) const OP_ACCEPT: u8 = 2;
pub(super) const OP_READ: u8 = 3;
pub(super) const OP_WRITE: u8 = 4;
pub(super) const OP_WAIT_WRITABLE: u8 = 5;
pub(super) const OP_WAIT_CLOSE: u8 = 6;
pub(super) const OP_CLOSE_CONN: u8 = 7;
pub(super) const OP_CLOSE_LISTENER: u8 = 8;
pub(crate) const OP_SUBSCRIBE: u8 = 9;

/// Parses the handler name suffix of an `OP_SUBSCRIBE` wire frame, returning
/// `Ok(None)` for non-subscribe `io.tcp.listen` payloads.
pub(crate) fn parse_subscribe_handler(payload: &[u8]) -> Result<Option<&str>, HostcallError> {
    if payload.first() != Some(&OP_SUBSCRIBE) {
        return Ok(None);
    }
    let raw_name = payload.get(9..).filter(|s| !s.is_empty()).ok_or_else(|| {
        HostcallError::ExecutionFailed("missing inbound TCP subscribe handler name".into())
    })?;
    let name = std::str::from_utf8(raw_name).map_err(|_| {
        HostcallError::ExecutionFailed("invalid UTF-8 in inbound TCP subscribe handler name".into())
    })?;
    Ok(Some(name))
}

pub(super) const STATUS_OK: u8 = 0;
pub(super) const STATUS_DISCONNECTED: u8 = 1;
pub(super) const STATUS_WOULD_BLOCK: u8 = 2;

const MAX_LISTENERS_PER_ACTOR: usize = 16;
const MAX_CONNS_PER_ACTOR: usize = 1024;
pub(super) const MAX_READ_CHUNK: usize = 16_384;
pub(super) const READ_BUFFER_LIMIT: usize = 65_536;
pub(super) const WRITE_QUEUE_LIMIT: usize = 65_536;
pub(super) const CONN_BASE_CHARGE: usize = 4096;
pub(super) const LISTENER_BASE_CHARGE: usize = 2048;

mod ops;
mod read;
#[cfg(test)]
mod tests;
mod write;

use ops::execute_op;
use read::ReadState;

pub(super) struct InboundNetwork {
    pub(super) handle: OnceLock<tokio::runtime::Handle>,
    pub(super) closed: AtomicBool,
    pub(super) runtime: Mutex<Option<tokio::runtime::Runtime>>,
    pub(super) sockets: Arc<Semaphore>,
}

impl InboundNetwork {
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
                .max_blocking_threads(2)
                .thread_name("wings-inbound-net")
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

pub(crate) fn inbound_network(limit: usize) -> Box<dyn NetworkDriver> {
    Box::new(Arc::new(InboundNetwork {
        handle: OnceLock::new(),
        closed: AtomicBool::new(false),
        runtime: Mutex::new(None),
        sockets: Arc::new(Semaphore::new(limit)),
    }))
}

impl NetworkDriver for Arc<InboundNetwork> {
    fn bind(&self) -> Arc<dyn ConnectionSet> {
        Arc::new(InboundSessions {
            state: Mutex::new(SessionState::default()),
            network: self.clone(),
        })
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

#[derive(Default)]
pub(super) struct SessionState {
    listeners: Vec<ListenerSlot>,
    conns: Vec<ConnSlot>,
    free_conns: Vec<usize>,
}

struct ListenerSlot {
    generation: u32,
    entry: Option<Arc<ListenerEntry>>,
}

pub(super) struct ListenerEntry {
    pub(super) listener: TcpListener,
    pub(super) closed: AtomicBool,
    closed_notify: Notify,
    pub(super) _permit: OwnedSemaphorePermit,
    pub(super) _charge: Reservation,
}

struct ConnSlot {
    generation: u32,
    entry: Option<Arc<ConnEntry>>,
}

#[derive(Default)]
pub(super) struct WriteQueue {
    pub(super) buf: std::collections::VecDeque<u8>,
    pub(super) _charge: Option<Reservation>,
}

impl WriteQueue {
    pub(super) fn pending_len(&self) -> usize {
        self.buf.len()
    }
}

pub(super) struct ReadAux {
    read_lock: AsyncMutex<()>,
    read_state: Mutex<ReadState>,
    read_data_notify: Notify,
    read_space_notify: Notify,
    peer_eof_notify: Notify,
}

impl ReadAux {
    pub(super) fn new() -> Self {
        Self {
            read_lock: AsyncMutex::new(()),
            read_state: Mutex::new(ReadState::default()),
            read_data_notify: Notify::new(),
            read_space_notify: Notify::new(),
            peer_eof_notify: Notify::new(),
        }
    }
}

pub(super) struct ConnEntry {
    pub(super) stream: tokio::net::TcpStream,
    /// On-demand buffered-read state used only by `OP_READ` / `OP_WAIT_CLOSE`.
    /// Released once `OP_SUBSCRIBE` drains any pre-buffered bytes so idle
    /// subscribed connections do not retain ~300 B of unused read sync state.
    pub(super) read_aux: Mutex<Option<Arc<ReadAux>>>,
    pub(super) write_queue: Mutex<WriteQueue>,
    writable_notify: Notify,
    pub(super) subscribed: AtomicBool,
    pub(super) closed: AtomicBool,
    pub(super) closed_notify: Notify,
    pub(super) _permit: OwnedSemaphorePermit,
    pub(super) _charge: Reservation,
}

impl ConnEntry {
    pub(super) fn get_or_init_read_aux(&self) -> Arc<ReadAux> {
        let mut slot = self.read_aux.lock().unwrap_or_else(|err| err.into_inner());
        Arc::clone(slot.get_or_insert_with(|| Arc::new(ReadAux::new())))
    }

    pub(super) fn read_aux_if_present(&self) -> Option<Arc<ReadAux>> {
        self.read_aux
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub(super) fn clear_read_aux(&self) {
        if let Ok(mut slot) = self.read_aux.lock() {
            *slot = None;
        }
    }

    pub(super) fn mark_closed(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            if let Ok(mut q) = self.write_queue.lock() {
                *q = WriteQueue::default();
            }
            if let Some(aux) = self.read_aux.lock().ok().and_then(|mut slot| slot.take()) {
                if let Ok(mut r) = aux.read_state.lock() {
                    r.release_buffer();
                }
                aux.read_data_notify.notify_waiters();
                aux.read_space_notify.notify_waiters();
                aux.peer_eof_notify.notify_waiters();
            }
            self.closed_notify.notify_waiters();
            self.writable_notify.notify_waiters();
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

pub(super) struct InboundSessions {
    pub(super) state: Mutex<SessionState>,
    pub(super) network: Arc<InboundNetwork>,
}

impl std::fmt::Debug for InboundSessions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TcpListenSessions")
    }
}

impl Drop for InboundSessions {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        for slot in &mut state.listeners {
            if let Some(entry) = slot.entry.take() {
                entry.closed.store(true, Ordering::Release);
            }
        }
        for slot in &mut state.conns {
            if let Some(entry) = slot.entry.take() {
                entry.mark_closed();
            }
        }
    }
}

fn encode_handle(slot: usize, generation: u32) -> u64 {
    (u64::from(generation) << 32) | (slot as u64)
}

fn decode_handle(handle: u64) -> (usize, u32) {
    ((handle & 0xFFFF_FFFF) as usize, (handle >> 32) as u32)
}

pub(super) fn failed(msg: impl ToString) -> HostcallError {
    HostcallError::ExecutionFailed(msg.to_string())
}

pub(super) fn reserve(
    account: &ResourceAccount,
    bytes: usize,
) -> Result<Reservation, HostcallError> {
    account
        .reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })
        .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))
}

impl InboundSessions {
    pub(super) fn alloc_listener(&self, entry: Arc<ListenerEntry>) -> Result<u64, HostcallError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for (idx, slot) in state.listeners.iter_mut().enumerate() {
            if slot.entry.is_none() {
                slot.generation = slot.generation.wrapping_add(1).max(1);
                slot.entry = Some(entry);
                return Ok(encode_handle(idx, slot.generation));
            }
        }
        if state.listeners.len() >= MAX_LISTENERS_PER_ACTOR {
            return Err(HostcallError::ResourceExhausted(
                "per-actor TCP listener limit reached".into(),
            ));
        }
        let idx = state.listeners.len();
        state.listeners.push(ListenerSlot {
            generation: 1,
            entry: Some(entry),
        });
        Ok(encode_handle(idx, 1))
    }

    pub(super) fn get_listener(&self, handle: u64) -> Option<Arc<ListenerEntry>> {
        let (idx, generation) = decode_handle(handle);
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .listeners
            .get(idx)
            .filter(|slot| slot.generation == generation)
            .and_then(|slot| slot.entry.clone())
    }

    pub(super) fn close_listener(&self, handle: u64) -> bool {
        let (idx, generation) = decode_handle(handle);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = state
            .listeners
            .get_mut(idx)
            .filter(|slot| slot.generation == generation)
        else {
            return false;
        };
        let Some(entry) = slot.entry.take() else {
            return false;
        };
        entry.closed.store(true, Ordering::Release);
        entry.closed_notify.notify_waiters();
        slot.generation = slot.generation.wrapping_add(1).max(1);
        true
    }

    pub(super) fn alloc_conn(&self, entry: Arc<ConnEntry>) -> Result<u64, HostcallError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = state.free_conns.pop() {
            let slot = &mut state.conns[idx];
            slot.entry = Some(entry);
            return Ok(encode_handle(idx, slot.generation));
        }
        if state.conns.len() >= MAX_CONNS_PER_ACTOR {
            return Err(HostcallError::ResourceExhausted(
                "per-actor inbound TCP connection limit reached".into(),
            ));
        }
        let idx = state.conns.len();
        state.conns.push(ConnSlot {
            generation: 1,
            entry: Some(entry),
        });
        Ok(encode_handle(idx, 1))
    }

    pub(super) fn get_conn(&self, handle: u64) -> Option<Arc<ConnEntry>> {
        let (idx, generation) = decode_handle(handle);
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .conns
            .get(idx)
            .filter(|slot| slot.generation == generation)
            .and_then(|slot| slot.entry.clone())
    }

    pub(super) fn close_conn(&self, handle: u64) -> bool {
        let (idx, generation) = decode_handle(handle);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = state
            .conns
            .get_mut(idx)
            .filter(|slot| slot.generation == generation)
        else {
            return false;
        };
        let Some(entry) = slot.entry.take() else {
            return false;
        };
        entry.mark_closed();
        slot.generation = slot.generation.wrapping_add(1).max(1);
        state.free_conns.push(idx);
        true
    }
}

struct InboundRequest {
    sessions: Arc<InboundSessions>,
    signal: Arc<Notify>,
    event_sink: Option<EventSink>,
    _charge: Reservation,
}

impl ConnectionSet for InboundSessions {
    fn prepare(
        self: Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
    ) -> Result<Arc<dyn NetworkRequest>, HostcallError> {
        self.prepare_with_sink(account, payload, None)
    }

    fn prepare_with_sink(
        self: Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
        sink: Option<EventSink>,
    ) -> Result<Arc<dyn NetworkRequest>, HostcallError> {
        let Some(&op) = payload.first() else {
            return Err(failed("missing inbound TCP operation"));
        };
        if !matches!(
            op,
            OP_BIND
                | OP_ACCEPT
                | OP_READ
                | OP_WRITE
                | OP_WAIT_WRITABLE
                | OP_WAIT_CLOSE
                | OP_CLOSE_CONN
                | OP_CLOSE_LISTENER
                | OP_SUBSCRIBE
        ) {
            return Err(failed("invalid inbound TCP operation"));
        }
        if op == OP_SUBSCRIBE && sink.is_none() {
            return Err(failed("missing inbound TCP subscribe event sink"));
        }
        let charge = reserve(account, 256)?;
        Ok(Arc::new(InboundRequest {
            sessions: self,
            signal: Arc::new(Notify::new()),
            event_sink: sink,
            _charge: charge,
        }))
    }
}

impl NetworkRequest for InboundRequest {
    fn cancel(&self) {
        self.signal.notify_one();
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
        if limit == 0 {
            return Err(HostcallError::PayloadTooLarge);
        }
        let network = self.sessions.network.clone();
        let (id, inflight) = driver.admit_network()?;
        let rt_handle = network.runtime_handle(driver.io_workers())?;
        let mut completion = NetworkCompletion {
            id,
            callback: Some(callback),
        };
        if matches!(
            payload[0],
            OP_WRITE | OP_CLOSE_CONN | OP_CLOSE_LISTENER | OP_SUBSCRIBE
        ) {
            let outcome = if Instant::now() >= deadline {
                Err(HostcallError::Timeout)
            } else {
                match payload[0] {
                    OP_WRITE => {
                        ops::try_sync_write(&self.sessions, &rt_handle, account, payload, limit)
                    }
                    OP_CLOSE_CONN => {
                        ops::try_sync_close_conn(&self.sessions, account, payload, limit)
                    }
                    OP_CLOSE_LISTENER => {
                        ops::try_sync_close_listener(&self.sessions, account, payload, limit)
                    }
                    OP_SUBSCRIBE => ops::try_sync_subscribe(
                        &self.sessions,
                        &rt_handle,
                        account,
                        payload,
                        limit,
                        self.event_sink.clone(),
                    ),
                    _ => unreachable!(),
                }
            };
            drop(inflight);
            completion.finish(outcome);
            return Ok(id);
        }
        let job_charge = reserve(account, payload.len() + 512)?;
        let mut data = Vec::new();
        data.try_reserve_exact(payload.len())
            .map_err(|err| HostcallError::ResourceExhausted(err.to_string()))?;
        data.extend_from_slice(payload);

        let account = account.clone();
        let sockets = network.sockets.clone();
        rt_handle.spawn(async move {
            let outcome = run_job(&self, &account, &data, deadline, limit, sockets).await;
            drop(job_charge);
            drop(inflight);
            completion.finish(outcome);
        });
        Ok(id)
    }
}

async fn run_job(
    req: &InboundRequest,
    account: &ResourceAccount,
    payload: &[u8],
    deadline: Instant,
    limit: usize,
    sockets: Arc<Semaphore>,
) -> Result<HostcallResponse, HostcallError> {
    if Instant::now() >= deadline {
        return Err(HostcallError::Timeout);
    }
    let signal = req.signal.clone();
    tokio::select! {
        biased;
        _ = signal.notified() => Err(HostcallError::Cancelled),
        _ = tokio::time::sleep_until(deadline.into()) => Err(HostcallError::Timeout),
        res = execute_op(&req.sessions, account, payload, limit, sockets, req.event_sink.clone()) => res,
    }
}
