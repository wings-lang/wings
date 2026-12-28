use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::{
    CancellationToken, CapabilityGrant, HostcallContext, HostcallError, HostcallResponse,
    MAX_HOSTCALL_PAYLOAD_BYTES, Reservation, ResourceAccount, Resources,
};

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
    ports: RwLock<BTreeMap<String, crate::host::port::PortConfig>>,
    config: AsyncDriverConfig,
    capabilities: RwLock<BTreeMap<String, Arc<dyn AsyncHostCapability>>>,
    queue: Mutex<QueueState>,
    wake: Condvar,
    threads: Mutex<Vec<JoinHandle<()>>>,
    inflight: AtomicUsize,
    next_id: AtomicU64,
    closed: AtomicBool,
    #[cfg(test)]
    fail_spawns: std::sync::atomic::AtomicUsize,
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
                ports: RwLock::new(BTreeMap::new()),
                config: AsyncDriverConfig {
                    workers,
                    io_workers: config.io_workers.clamp(1, 8),
                    max_inflight,
                    inbound_max_sockets,
                },
                capabilities: RwLock::new(BTreeMap::new()),
                queue: crate::native::sync::mutex(QueueState {
                    jobs: VecDeque::new(),
                    closed: false,
                }),
                wake: Condvar::new(),
                threads: crate::native::sync::mutex(Vec::new()),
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
        let handler: Arc<dyn AsyncHostCapability> = match grant.ports.get(capability) {
            Some(port) => port.handler.clone(),
            None => self
                .inner
                .capabilities
                .read()
                .ok()
                .and_then(|guard| guard.get(capability).cloned())
                .ok_or_else(|| HostcallError::UnknownCapability(capability.to_string()))?,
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
        {
            let mut state = self
                .inner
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
            self.inner.wake.notify_one();
        }
        if self.spawn_workers() == 0 {
            self.fail_pending_jobs(wings_abi::STATUS_HOSTCALL_REJECTED);
        }
        Ok(request_id)
    }

    fn spawn_workers(&self) -> usize {
        let mut threads = self
            .inner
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
                .name(format!("wings-io-driver-{idx}"))
                .spawn(move || driver_worker_loop(inner))
            {
                threads.push(handle);
            }
        }
        threads.len()
    }

    fn fail_pending_jobs(&self, status: u32) {
        let jobs = {
            let mut state = self
                .inner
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
        let dropped_jobs = {
            let mut state = self
                .inner
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.closed = true;
            let jobs: Vec<_> = state.jobs.drain(..).collect();
            self.inner.inflight.fetch_sub(jobs.len(), Ordering::AcqRel);
            self.inner.wake.notify_all();
            jobs
        };
        // Queued jobs never started: complete them as cancelled so every
        // accepted submission still observes exactly one completion.
        complete_without_running(dropped_jobs, wings_abi::STATUS_CANCELLED);
        if let Some(network) = &self.inner.network {
            network.shutdown();
        }
        if let Some(inbound) = &self.inner.inbound {
            inbound.shutdown();
        }
        let handles: Vec<_> = {
            let mut threads = self
                .inner
                .threads
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            threads.drain(..).collect()
        };
        for handle in handles {
            let _ = handle.join();
        }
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

fn complete_without_running(jobs: Vec<PendingJob>, status: u32) {
    for job in jobs {
        let PendingJob {
            request_id,
            payload,
            _payload_charge,
            on_complete,
            ..
        } = job;
        drop(_payload_charge);
        drop(payload);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            on_complete(request_id, status, None);
        }));
    }
}

fn driver_worker_loop(inner: Arc<DriverInner>) {
    loop {
        let job = {
            let mut state = inner
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loop {
                if let Some(job) = state.jobs.pop_front() {
                    break Some(job);
                }
                if state.closed {
                    break None;
                }
                state = inner
                    .wake
                    .wait(state)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        };
        let Some(job) = job else {
            return;
        };
        let inflight = JobInflightGuard(Arc::clone(&inner));
        let PendingJob {
            request_id,
            handler,
            account,
            cancellation,
            deadline,
            max_response_bytes,
            payload,
            _payload_charge,
            on_complete,
        } = job;

        let ctx = HostcallContext {
            account: &account,
            cancellation: &cancellation,
            deadline,
            max_response_bytes,
        };
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match ctx.check_control() {
                Ok(()) => handler.execute(&ctx, &payload),
                Err(err) => Err(err),
            }))
            .unwrap_or_else(|_| {
                Err(HostcallError::ExecutionFailed(
                    "async host capability panicked".into(),
                ))
            });
        drop(_payload_charge);
        drop(payload);

        let outcome = outcome.and_then(|response| {
            (response.as_slice().len() <= max_response_bytes)
                .then_some(response)
                .ok_or(HostcallError::PayloadTooLarge)
        });
        complete_job(request_id, on_complete, outcome);
        drop(inflight);
    }
}

fn complete_job(
    request_id: u64,
    on_complete: AsyncCompletion,
    outcome: Result<HostcallResponse, HostcallError>,
) {
    let (status, response) = match outcome {
        Ok(resp) => (wings_abi::STATUS_OK, Some(resp)),
        Err(HostcallError::Cancelled) => (wings_abi::STATUS_CANCELLED, None),
        Err(HostcallError::Timeout) => (wings_abi::STATUS_TIMEOUT, None),
        Err(HostcallError::ResourceExhausted(_)) => (wings_abi::STATUS_HEAP_EXHAUSTED, None),
        Err(_) => (wings_abi::STATUS_HOSTCALL_REJECTED, None),
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        on_complete(request_id, status, response);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct SlowReverseCapability {
        delay: Duration,
    }

    impl AsyncHostCapability for SlowReverseCapability {
        fn name(&self) -> &str {
            "io.reverse"
        }

        fn execute(
            &self,
            context: &HostcallContext<'_>,
            payload: &[u8],
        ) -> Result<HostcallResponse, HostcallError> {
            std::thread::sleep(self.delay);
            context.check_control()?;
            let mut out = payload.to_vec();
            out.reverse();
            context.respond_owned(out)
        }
    }

    struct PanicCapability;

    impl AsyncHostCapability for PanicCapability {
        fn name(&self) -> &str {
            "io.panic"
        }

        fn execute(
            &self,
            _context: &HostcallContext<'_>,
            _payload: &[u8],
        ) -> Result<HostcallResponse, HostcallError> {
            panic!("injected async capability panic");
        }
    }

    fn submit_for_test(
        driver: &AsyncDriver,
        account: &ResourceAccount,
        capability: &str,
        tx: &mpsc::Sender<(u64, u32, Vec<u8>)>,
    ) -> u64 {
        let grant = CapabilityGrant::new(["io.reverse", "io.panic"]);
        let cancel = CancellationToken::default();
        driver
            .submit(
                AsyncJobRequest {
                    grant: &grant,
                    account,
                    cancellation: &cancel,
                    timeout: Duration::from_secs(2),
                    capability,
                    payload: b"abc",
                },
                Box::new({
                    let tx = tx.clone();
                    move |id, status, response| {
                        let body = response.map(|r| r.as_slice().to_vec()).unwrap_or_default();
                        let _ = tx.send((id, status, body));
                    }
                }),
            )
            .unwrap()
    }

    #[test]
    fn async_driver_recovers_from_spawn_failure_and_capability_panic() {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let baseline = runtime.used();
        let driver = AsyncDriver::new(AsyncDriverConfig {
            workers: 1,
            max_inflight: 4,
            ..AsyncDriverConfig::default()
        });
        driver.register(Arc::new(SlowReverseCapability {
            delay: Duration::ZERO,
        }));
        driver.register(Arc::new(PanicCapability));
        driver.inner.fail_spawns.store(1, Ordering::Release);

        let (tx, rx) = mpsc::channel();
        let spawn_failed = submit_for_test(&driver, &process, "io.reverse", &tx);
        let (id, status, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(id, spawn_failed);
        assert_eq!(status, wings_abi::STATUS_HOSTCALL_REJECTED);
        assert!(body.is_empty());
        assert_eq!(driver.inflight(), 0, "failed spawn must refund inflight");

        let panicked = submit_for_test(&driver, &process, "io.panic", &tx);
        let (id, status, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(id, panicked);
        assert_eq!(status, wings_abi::STATUS_HOSTCALL_REJECTED);
        assert!(body.is_empty());
        let deadline = Instant::now() + Duration::from_secs(2);
        while driver.inflight() != 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(driver.inflight(), 0, "panic must refund inflight");

        let completed = submit_for_test(&driver, &process, "io.reverse", &tx);
        let (id, status, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(id, completed);
        assert_eq!(status, wings_abi::STATUS_OK);
        assert_eq!(body, b"cba");

        driver.shutdown();
        assert_eq!(runtime.used(), baseline);
    }

    #[test]
    fn async_driver_shutdown_completes_queued_jobs_as_cancelled() {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let baseline = runtime.used();
        let driver = AsyncDriver::new(AsyncDriverConfig {
            workers: 1,
            max_inflight: 4,
            ..AsyncDriverConfig::default()
        });
        driver.register(Arc::new(SlowReverseCapability {
            delay: Duration::from_millis(100),
        }));

        let (tx, rx) = mpsc::channel();
        let running = submit_for_test(&driver, &process, "io.reverse", &tx);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !driver.inner.queue.lock().unwrap().jobs.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let queued = submit_for_test(&driver, &process, "io.reverse", &tx);
        driver.shutdown();

        let mut results: Vec<_> = rx.try_iter().collect();
        results.sort_by_key(|(id, _, _)| *id);
        assert_eq!(results.len(), 2, "every accepted job must complete once");
        assert_eq!(results[0].0, running);
        assert_eq!(results[0].1, wings_abi::STATUS_OK);
        assert_eq!(results[1].0, queued);
        assert_eq!(results[1].1, wings_abi::STATUS_CANCELLED);
        assert!(results[1].2.is_empty());
        assert_eq!(driver.inflight(), 0);
        assert_eq!(runtime.used(), baseline);
    }

    #[test]
    fn async_driver_executes_off_worker_and_refunds_account_on_completion() {
        let limits = Resources {
            bytes: 2 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let baseline = runtime.used();

        let driver = AsyncDriver::new(AsyncDriverConfig {
            workers: 1,
            max_inflight: 4,
            ..AsyncDriverConfig::default()
        });
        driver.register(Arc::new(SlowReverseCapability {
            delay: Duration::from_millis(15),
        }));

        let grant = CapabilityGrant::new(["io.reverse"]);
        let cancel = CancellationToken::default();
        let (tx, rx) = mpsc::channel();
        let caller_thread = std::thread::current().id();
        let req_id = driver
            .submit(
                AsyncJobRequest {
                    grant: &grant,
                    account: &process,
                    cancellation: &cancel,
                    timeout: Duration::from_secs(2),
                    capability: "io.reverse",
                    payload: b"wings-io",
                },
                Box::new(move |id, status, resp| {
                    let worker_thread = std::thread::current().id();
                    let body = resp.map(|r| r.as_slice().to_vec()).unwrap_or_default();
                    let _ = tx.send((id, status, body, worker_thread));
                }),
            )
            .unwrap();
        let (done_id, status, body, worker_thread) =
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(done_id, req_id);
        assert_eq!(status, wings_abi::STATUS_OK);
        assert_eq!(body, b"oi-sgniw");
        assert_ne!(worker_thread, caller_thread);

        driver.shutdown();
        assert_eq!(runtime.used(), baseline);
    }

    #[test]
    fn async_driver_enforces_capability_grant_and_cancellation() {
        let limits = Resources {
            bytes: 1 << 20,
            processes: 4,
            ..Resources::default()
        };
        let runtime = ResourceAccount::runtime(limits);
        let tenant = runtime.tenant_accounted(limits).unwrap();
        let process = tenant.process_accounted(limits).unwrap();
        let baseline = runtime.used();

        let driver = AsyncDriver::new(AsyncDriverConfig::default());
        driver.register(Arc::new(SlowReverseCapability {
            delay: Duration::ZERO,
        }));

        let empty_grant = CapabilityGrant::default();
        let cancel = CancellationToken::default();
        let err = driver
            .submit(
                AsyncJobRequest {
                    grant: &empty_grant,
                    account: &process,
                    cancellation: &cancel,
                    timeout: Duration::from_secs(1),
                    capability: "io.reverse",
                    payload: b"x",
                },
                Box::new(|_, _, _| {}),
            )
            .unwrap_err();
        assert!(matches!(err, HostcallError::Unauthorized(_)));

        cancel.cancel();
        let grant = CapabilityGrant::new(["io.reverse"]);
        let err = driver
            .submit(
                AsyncJobRequest {
                    grant: &grant,
                    account: &process,
                    cancellation: &cancel,
                    timeout: Duration::from_secs(1),
                    capability: "io.reverse",
                    payload: b"x",
                },
                Box::new(|_, _, _| {}),
            )
            .unwrap_err();
        assert_eq!(err, HostcallError::Cancelled);

        driver.shutdown();
        assert_eq!(runtime.used(), baseline);
    }
}
