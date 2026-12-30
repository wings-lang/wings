use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{
    CancellationToken, CapabilityGrant, HostcallContext, HostcallError, HostcallResponse,
    MAX_HOSTCALL_PAYLOAD_BYTES, Reservation, ResourceAccount, Resources,
};

mod lane;
#[cfg(test)]
mod tests;

use lane::{WorkerLane, complete_job, complete_without_running, driver_worker_loop};

pub const DEFAULT_ASYNC_DRIVER_WORKERS: usize = 2;
pub const DEFAULT_ASYNC_DRIVER_MAX_INFLIGHT: usize = 1024;
pub const DEFAULT_INBOUND_MAX_SOCKETS: usize = 1024;
pub const MAX_INBOUND_SOCKETS: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AsyncDriverConfig {
    pub workers: usize,
    pub io_workers: usize,
    pub max_inflight: usize,
    pub inbound_max_sockets: usize,
}

impl Default for AsyncDriverConfig {
    fn default() -> Self {
        Self {
            workers: DEFAULT_ASYNC_DRIVER_WORKERS,
            io_workers: 1,
            max_inflight: DEFAULT_ASYNC_DRIVER_MAX_INFLIGHT,
            inbound_max_sockets: DEFAULT_INBOUND_MAX_SOCKETS,
        }
    }
}

/// A controlled native I/O capability executed on the dedicated asynchronous
/// driver pool, never on an actor worker thread and never pinning a managed
/// coroutine stack.
pub trait AsyncHostCapability: Send + Sync {
    fn name(&self) -> &str;
    fn execute(
        &self,
        context: &HostcallContext<'_>,
        payload: &[u8],
    ) -> Result<HostcallResponse, HostcallError>;
}

pub(crate) type AsyncCompletion = Box<dyn FnOnce(u64, u32, Option<HostcallResponse>) + Send>;
pub(crate) type EventSink = Arc<dyn Fn(&[u8]) -> Result<(), crate::RuntimeError> + Send + Sync>;

pub(crate) struct AsyncJobRequest<'a> {
    pub grant: &'a CapabilityGrant,
    pub account: &'a ResourceAccount,
    pub cancellation: &'a CancellationToken,
    pub timeout: Duration,
    pub capability: &'a str,
    pub payload: &'a [u8],
}

pub(crate) trait NetPoolShutdown: Send + Sync {
    fn as_any(&self) -> &(dyn std::any::Any + Send + Sync);
    fn shutdown(&self);
}

pub(crate) trait NetworkDriver: Send + Sync {
    fn bind(&self) -> Arc<dyn ConnectionSet>;
    fn bind_with_policy(&self, _policy: crate::OutboundTcpPolicy) -> Arc<dyn ConnectionSet> {
        self.bind()
    }
    fn shutdown(&self);
    fn set_outbound_policy(&self, _policy: crate::OutboundTcpPolicy) -> Result<(), String> {
        Ok(())
    }
    fn outbound_policy(&self) -> Option<crate::OutboundTcpPolicy> {
        None
    }
    fn policy_denied_count(&self) -> u64 {
        0
    }
}

pub(crate) trait ConnectionSet: Send + Sync + std::fmt::Debug {
    fn prepare(
        self: Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
    ) -> Result<Arc<dyn NetworkRequest>, HostcallError>;

    fn prepare_with_sink(
        self: Arc<Self>,
        account: &ResourceAccount,
        payload: &[u8],
        _sink: Option<EventSink>,
    ) -> Result<Arc<dyn NetworkRequest>, HostcallError> {
        self.prepare(account, payload)
    }
}

pub(crate) trait NetworkRequest: Send + Sync {
    fn cancel(&self);
    fn submit(
        self: Arc<Self>,
        driver: &AsyncDriver,
        account: &ResourceAccount,
        deadline: Instant,
        limit: usize,
        payload: &[u8],
        callback: AsyncCompletion,
    ) -> Result<u64, HostcallError>;

    /// Optional shared-backing submission entry point allowing outbound
    /// transports to construct zero-copy segmented `IoBuf` writes directly
    /// from an immutable `SharedBytes` buffer.
    #[allow(clippy::too_many_arguments)]
    fn submit_shared(
        self: Arc<Self>,
        driver: &AsyncDriver,
        account: &ResourceAccount,
        deadline: Instant,
        limit: usize,
        payload: &[u8],
        _shared: Option<crate::heap::SharedBytes>,
        callback: AsyncCompletion,
    ) -> Result<u64, HostcallError> {
        self.submit(driver, account, deadline, limit, payload, callback)
    }
}

struct PendingJob {
    request_id: u64,
    handler: Arc<dyn AsyncHostCapability>,
    account: ResourceAccount,
    cancellation: CancellationToken,
    deadline: Instant,
    max_response_bytes: usize,
    payload: Vec<u8>,
    _payload_charge: Reservation,
    on_complete: AsyncCompletion,
}

struct QueueState {
    jobs: VecDeque<PendingJob>,
    closed: bool,
}

struct JobInflightGuard(Arc<DriverInner>);

impl Drop for JobInflightGuard {
    fn drop(&mut self) {
        self.0.inflight.fetch_sub(1, Ordering::AcqRel);
    }
}

struct DriverInner {
    network: Option<Box<dyn NetworkDriver>>,
    inbound: Option<Box<dyn NetworkDriver>>,
    net_pool: Mutex<Option<Arc<dyn NetPoolShutdown>>>,
    ports: RwLock<BTreeMap<String, crate::host::port::PortConfig>>,
    config: AsyncDriverConfig,
    capabilities: RwLock<BTreeMap<String, Arc<dyn AsyncHostCapability>>>,
    local_lane: WorkerLane,
    port_lane: WorkerLane,
    inflight: AtomicUsize,
    next_id: AtomicU64,
    closed: AtomicBool,
    #[cfg(test)]
    fail_spawns: std::sync::atomic::AtomicUsize,
}

impl DriverInner {
    fn lane(&self, is_port: bool) -> &WorkerLane {
        if is_port {
            &self.port_lane
        } else {
            &self.local_lane
        }
    }
}

#[derive(Clone)]
pub(crate) struct AsyncDriver {
    inner: Arc<DriverInner>,
}

impl AsyncDriver {
    #[cfg(test)]
    fn new(config: AsyncDriverConfig) -> Self {
        Self::configured(config, None, None)
    }

    pub(crate) fn configured(
        config: AsyncDriverConfig,
        network: Option<crate::host::drivers::NetworkFactory>,
        inbound: Option<crate::host::drivers::NetworkFactory>,
    ) -> Self {
        let workers = config.workers.clamp(1, 16);
        let max_inflight = config.max_inflight.clamp(1, 65536);
        let inbound_max_sockets = config.inbound_max_sockets.clamp(1, MAX_INBOUND_SOCKETS);
        Self {
            inner: Arc::new(DriverInner {
                network: network.map(|create| create(max_inflight)),
                inbound: inbound.map(|create| create(inbound_max_sockets)),
                net_pool: Mutex::new(None),
                ports: RwLock::new(BTreeMap::new()),
                config: AsyncDriverConfig {
                    workers,
                    io_workers: config.io_workers.clamp(1, 8),
                    max_inflight,
                    inbound_max_sockets,
                },
                capabilities: RwLock::new(BTreeMap::new()),
                local_lane: WorkerLane::new("wings-io-driver"),
                port_lane: WorkerLane::new("wings-port-driver"),
                inflight: AtomicUsize::new(0),
                next_id: AtomicU64::new(1),
                closed: AtomicBool::new(false),
                #[cfg(test)]
                fail_spawns: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }

    pub(crate) fn register(&self, capability: Arc<dyn AsyncHostCapability>) {
        if let Ok(mut guard) = self.inner.capabilities.write() {
            guard.insert(capability.name().to_string(), capability);
        }
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.inner
            .capabilities
            .read()
            .is_ok_and(|items| items.contains_key(name))
    }

    pub(crate) fn register_port(
        &self,
        config: crate::host::port::PortConfig,
    ) -> Result<(), String> {
        let mut ports = self
            .inner
            .ports
            .write()
            .map_err(|_| "port registry unavailable")?;
        if ports.contains_key(&config.name) || self.contains(&config.name) {
            return Err(format!("duplicate port {}", config.name));
        }
        ports.insert(config.name.clone(), config);
        Ok(())
    }

    pub(crate) fn bind(
        &self,
        name: &str,
        grant: &mut CapabilityGrant,
        tcp_narrow: Option<&crate::OutboundTcpPolicy>,
    ) -> Result<bool, String> {
        if name == crate::TCP_IO_CAPABILITY {
            let Some(driver) = self.inner.network.as_ref() else {
                return Ok(false);
            };
            let Some(ceiling) = driver.outbound_policy() else {
                return Err(
                    "io.tcp requires an explicit outbound TCP policy (--tcp-allow <rule,...>, use '--tcp-allow *' for unrestricted, or SchedulerHandle::set_outbound_tcp_policy)".into(),
                );
            };
            let effective = match tcp_narrow {
                Some(narrow) => ceiling.intersect(narrow),
                None => ceiling,
            };
            grant.tcp = Some(driver.bind_with_policy(effective));
            return Ok(true);
        }
        if name == crate::TCP_LISTEN_CAPABILITY {
            grant.tcp_listen = self.inner.inbound.as_ref().map(|driver| driver.bind());
            return Ok(grant.tcp_listen.is_some());
        }
        if let Ok(ports) = self.inner.ports.read()
            && let Some(config) = ports.get(name)
        {
            grant.ports.insert(name.into(), config.bind());
            return Ok(true);
        }
        Ok(self.contains(name))
    }

    pub(crate) fn io_workers(&self) -> usize {
        self.inner.config.io_workers
    }

    pub(crate) fn shared_net_pool(
        &self,
        init: impl FnOnce() -> Arc<dyn NetPoolShutdown>,
    ) -> Option<Arc<dyn NetPoolShutdown>> {
        if self.inner.closed.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self
            .inner
            .net_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if self.inner.closed.load(Ordering::Acquire) {
            return None;
        }
        Some(Arc::clone(guard.get_or_insert_with(init)))
    }

    pub(crate) fn inflight(&self) -> usize {
        self.inner.inflight.load(Ordering::Acquire)
    }

    pub(crate) fn set_outbound_tcp_policy(
        &self,
        policy: crate::OutboundTcpPolicy,
    ) -> Result<(), String> {
        let Some(network) = self.inner.network.as_ref() else {
            return Err("outbound TCP driver not linked".into());
        };
        network.set_outbound_policy(policy)
    }

    pub(crate) fn outbound_tcp_denied(&self) -> u64 {
        self.inner
            .network
            .as_ref()
            .map_or(0, |network| network.policy_denied_count())
    }

    pub(crate) fn admit_network(&self) -> Result<(u64, impl Send + use<>), HostcallError> {
        self.admit_inflight()?;
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        Ok((id, JobInflightGuard(self.inner.clone())))
    }

    fn admit_inflight(&self) -> Result<(), HostcallError> {
        let mut cur = self.inner.inflight.load(Ordering::Acquire);
        loop {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err(HostcallError::Cancelled);
            }
            if cur >= self.inner.config.max_inflight {
                return Err(HostcallError::ResourceExhausted(
                    "async I/O driver inflight limit reached".into(),
                ));
            }
            match self.inner.inflight.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    if self.inner.closed.load(Ordering::Acquire) {
                        self.inner.inflight.fetch_sub(1, Ordering::AcqRel);
                        return Err(HostcallError::Cancelled);
                    }
                    return Ok(());
                }
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn submit(
        &self,
        request: AsyncJobRequest<'_>,
        on_complete: AsyncCompletion,
    ) -> Result<u64, HostcallError> {
        let AsyncJobRequest {
            grant,
            account,
            cancellation,
            timeout,
            capability,
            payload,
        } = request;
        if self.inner.closed.load(Ordering::Acquire)
            || cancellation.is_cancelled()
            || CancellationToken::actor_cancellation(account).is_cancelled()
        {
            return Err(HostcallError::Cancelled);
        }
        if payload.len() > MAX_HOSTCALL_PAYLOAD_BYTES {
            return Err(HostcallError::PayloadTooLarge);
        }
        if !grant.allows(capability) {
            return Err(HostcallError::Unauthorized(capability.to_string()));
        }
        let (handler, is_port): (Arc<dyn AsyncHostCapability>, bool) =
            match grant.ports.get(capability) {
                Some(port) => (port.handler.clone(), true),
                None => (
                    self.inner
                        .capabilities
                        .read()
                        .ok()
                        .and_then(|guard| guard.get(capability).cloned())
                        .ok_or_else(|| HostcallError::UnknownCapability(capability.to_string()))?,
                    false,
                ),
            };
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(HostcallError::Timeout)?;

        let payload_charge = account
            .reserve(Resources {
                bytes: (payload.len() + std::mem::size_of::<PendingJob>()) as u64,
                ..Resources::default()
            })
            .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
        let mut owned_payload = Vec::new();
        owned_payload
            .try_reserve_exact(payload.len())
            .map_err(|e| HostcallError::ResourceExhausted(e.to_string()))?;
        owned_payload.extend_from_slice(payload);

        self.admit_inflight()?;
        let request_id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let lane = self.inner.lane(is_port);
        {
            let mut state = lane
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.closed {
                self.inner.inflight.fetch_sub(1, Ordering::AcqRel);
                return Err(HostcallError::Cancelled);
            }
            state.jobs.push_back(PendingJob {
                request_id,
                handler,
                account: account.clone(),
                cancellation: cancellation.clone(),
                deadline,
                max_response_bytes: grant.max_response_bytes(),
                payload: owned_payload,
                _payload_charge: payload_charge,
                on_complete,
            });
            lane.wake.notify_one();
        }
        if self.spawn_workers(is_port) == 0 {
            self.fail_pending_jobs(is_port, wings_abi::STATUS_HOSTCALL_REJECTED);
        }
        Ok(request_id)
    }

    fn spawn_workers(&self, is_port: bool) -> usize {
        let lane = self.inner.lane(is_port);
        let mut threads = lane
            .threads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.inner.closed.load(Ordering::Acquire) {
            return 0;
        }
        let mut index = 0;
        while index < threads.len() {
            if threads[index].is_finished() {
                let handle = threads.swap_remove(index);
                let _ = handle.join();
            } else {
                index += 1;
            }
        }
        for idx in threads.len()..self.inner.config.workers {
            #[cfg(test)]
            if self.inner.fail_spawns.load(Ordering::Acquire) > 0 {
                self.inner.fail_spawns.fetch_sub(1, Ordering::AcqRel);
                continue;
            }
            let inner = Arc::clone(&self.inner);
            if let Ok(handle) = std::thread::Builder::new()
                .name(format!("{}-{idx}", lane.name_prefix))
                .spawn(move || driver_worker_loop(inner, is_port))
            {
                threads.push(handle);
            }
        }
        threads.len()
    }

    fn fail_pending_jobs(&self, is_port: bool, status: u32) {
        let lane = self.inner.lane(is_port);
        let jobs = {
            let mut state = lane
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let jobs: Vec<_> = state.jobs.drain(..).collect();
            self.inner.inflight.fetch_sub(jobs.len(), Ordering::AcqRel);
            jobs
        };
        complete_without_running(jobs, status);
    }

    pub(crate) fn shutdown(&self) {
        if self.inner.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let mut dropped_jobs = self.inner.local_lane.drain_on_close(&self.inner.inflight);
        dropped_jobs.extend(self.inner.port_lane.drain_on_close(&self.inner.inflight));
        // Queued jobs never started: complete them as cancelled so every
        // accepted submission still observes exactly one completion.
        complete_without_running(dropped_jobs, wings_abi::STATUS_CANCELLED);
        if let Some(network) = &self.inner.network {
            network.shutdown();
        }
        if let Some(inbound) = &self.inner.inbound {
            inbound.shutdown();
        }
        let net_pool = self
            .inner
            .net_pool
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        if let Some(pool) = net_pool {
            pool.shutdown();
        }
        self.inner.local_lane.join_all();
        self.inner.port_lane.join_all();
    }
}

pub(crate) struct NetworkCompletion {
    pub(crate) id: u64,
    pub(crate) callback: Option<AsyncCompletion>,
}

impl NetworkCompletion {
    pub(crate) fn finish(&mut self, outcome: Result<HostcallResponse, HostcallError>) {
        if let Some(callback) = self.callback.take() {
            complete_job(self.id, callback, outcome);
        }
    }
}

impl Drop for NetworkCompletion {
    fn drop(&mut self) {
        self.finish(Err(HostcallError::Cancelled));
    }
}
