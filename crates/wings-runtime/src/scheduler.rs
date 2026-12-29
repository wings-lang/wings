//! Multi-worker preemptive actor scheduler: O(1) slot/generation addressing,
//! lock-free mailboxes, timers, monitors, supervision, and async host I/O.

mod actor_slot;
mod async_io;
mod clock;
mod effect_target;
mod handle;
mod handle_ops;
mod ingress;
use crate::lazy_table;
mod requests;
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::host::values::HostMessage;
use crate::ingress_requests::{ReplyPublisher, ReplyTable};
use crate::message_values::{BytePayload, ListPayload, MessageArguments};
use crate::{
    CancellationToken, DetachedProcess, ExecutionFault, ExecutionSnapshot, HandlerId,
    IngressRequest, MessageValue, Reservation, ResourceAccount, ResourceLevel, Resources,
    ScalarModule, StackPool,
};

mod cpu;
mod deferred_replies;
pub(crate) use deferred_replies::DeferredCancel;
mod envelope;
mod forward;
mod handler_latency;
pub(crate) mod locks;
mod mailbox;
mod monitors;
#[cfg(feature = "transfer-probe")]
mod pool_probe;
mod queue_gauge;
mod ready;
#[cfg(feature = "transfer-probe")]
mod retention_probe;
mod run;
mod send_after_fast;
mod shared;
mod slices;
mod slot_pool;
mod spawn;
mod startup;
mod state;
mod sup_tree;
mod sup_tree_dynamic;
mod supervisor;
mod timing_wheel;
use timing_wheel::{AdmittedTimer, ScheduledTimer, TimerEntry};
mod trace;
mod virtual_time;
mod yields;

#[cfg(test)]
use actor_slot::RetiredActorHandle;
use actor_slot::{Actor, ActorMailbox, ActorMeta, RetiredActor, Slot, clear_timers};
pub use cpu::SchedulerWorkerCpu;
use envelope::*;
pub(crate) use envelope::{BoxedEnvelopePayload, SingleSharedBytes};
pub use handle::SchedulerHandle;
pub use handler_latency::HandlerLatencySnapshot;
pub use locks::{
    SchedulerContentionMetrics, SchedulerContentionStatistics, SchedulerLockMetrics,
    SchedulerLockStatistics,
};
use mailbox::*;
use monitors::{MonitorArena, MonitorEntry, clear_monitors};
#[cfg(feature = "transfer-probe")]
pub use pool_probe::{MailboxChunkProbeStats, MessagePoolProbeStats, PayloadPoolProbeStats};
#[cfg(feature = "transfer-probe")]
pub fn message_pool_probe_stats() -> MessagePoolProbeStats {
    MessagePoolProbeStats {
        mailbox_chunks: pool_probe::mailbox_chunk_probe_stats(
            std::mem::size_of::<mailbox::Chunk>() as u64,
        ),
        payload_pools: envelope::payload::payload_pool_probe_stats(),
    }
}
pub use requests::RetireProbeStats;
#[cfg(feature = "transfer-probe")]
pub use retention_probe::SchedulerHeapRetentionSnapshot;
pub use run::LocalWorker;
pub use slices::{SchedulerSliceOutcome, SchedulerSliceSample, SchedulerSliceStatistics};
pub use supervisor::{
    SchedulerChildId, SchedulerRestartStatus, SchedulerSupervisor, SchedulerSupervisorEvent,
    SchedulerTermination,
};
pub use trace::{DeterministicTrace, MAX_TRACE_EVENTS, TraceEvent, TraceReplayError};
pub use yields::{SchedulerYieldSample, SchedulerYieldStatistics};
#[cfg(test)]
mod tests;

/// Per-actor-type configuration applied on spawn and restart (`None` uses bounded defaults).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActorSpawnPolicy {
    pub heap_records: Option<usize>,
    pub limits: Option<Resources>,
    /// Optional outbound TCP allowlist narrowed against the deployment ceiling.
    /// Narrowing can only intersect with, never widen, the scheduler policy.
    pub outbound_tcp_policy: Option<crate::OutboundTcpPolicy>,
}

const CHILD_DEFAULT_BYTES: u64 = 4 << 20;
const CHILD_DEFAULT_REQUESTS: u64 = 64;

const MAX_ACTORS: usize = wings_abi::MAX_ACTOR_SLOTS as usize;
/// Suspended tasks a worker can hold at once; each pins a coroutine stack
/// from the worker's `StackPool`, whose capacity is capped at this value.
const MAX_SUSPENDED_PER_WORKER: usize = crate::stack_pool::MAX_STACK_POOL_SLOTS;
const MAX_REQUESTS: usize = wings_abi::MAX_REQUEST_SLOTS as usize;
// Envelopes each claim prefetch drains from the shared ring into the owner
// stash, amortizing `head_atomic` stores across that many messages (the same
// trick BEAM uses when it moves a run of msgin items into the private queue).
const CLAIM_PREFETCH: usize = 8;
/// Default message quota for actors created by language `spawn` when no
/// policy sets `limits`: the parent's quota clamped to this, so a wide entry
/// quota (such as the `serve` gateway's) is not copied into every leaf actor.
const CHILD_DEFAULT_MESSAGES: u64 = 16;
/// Heap records given to a spawned child whose actor type needs a heap when
/// its parent has none to copy.
const CHILD_HEAP_RECORDS: usize = 64;
const THREAD_STACK: usize = 2 << 20;
static NEXT_SCHEDULER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
pub struct SchedulerConfig {
    pub drivers: crate::SchedulerDrivers,
    pub workers: usize,
    pub io_workers: usize,
    pub max_spin: Duration,
    pub capacity: usize,
    pub requests: usize,
    pub slice_steps: u64,
    pub quantum: Duration,
    pub yield_samples: usize,
    pub slice_samples: usize,
    pub lock_statistics: bool,
    pub lock_statistics_sample_stride: u64,
    /// Scheduler-wide ceiling for `send_after` timers; scales with the
    /// actor fleet a deployment supervises instead of staying hard-coded.
    pub max_timers: usize,
    /// Scheduler-wide ceiling for live `monitor` entries.
    pub max_monitors: usize,
    /// Scheduler-wide socket limit for `io.tcp.listen`, including listeners.
    pub inbound_max_sockets: usize,
    /// Opt-in diagnostic tracing for selected external requests. Disabled by
    /// default and never used by the normal benchmark measurement path.
    pub request_trace: Option<crate::RequestTraceConfig>,
    /// Test-mode virtual clock: timers, request deadlines, and supervision
    /// windows advance only through `SchedulerHandle::advance_time`.
    pub virtual_time: bool,
    /// Bounded deterministic trace capacity (`0` disables recording).
    pub trace_capacity: usize,
}

impl Default for SchedulerConfig {
    fn default() -> Self {
        Self::with_drivers(crate::SchedulerDrivers::full())
    }
}

impl SchedulerConfig {
    pub fn with_drivers(drivers: crate::SchedulerDrivers) -> Self {
        Self {
            drivers,
            workers: 2,
            io_workers: 1,
            max_spin: Duration::from_micros(1500),
            capacity: 64,
            requests: 64,
            slice_steps: 4096,
            quantum: Duration::from_millis(1),
            yield_samples: 0,
            slice_samples: 0,
            lock_statistics: false,
            lock_statistics_sample_stride: 1,
            max_timers: 1024,
            max_monitors: 1024,
            inbound_max_sockets: crate::host::async_driver::DEFAULT_INBOUND_MAX_SOCKETS,
            request_trace: None,
            virtual_time: false,
            trace_capacity: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SchedulerPid {
    scheduler: u64,
    slot: u32,
    generation: u32,
}

#[cfg(test)]
impl SchedulerPid {
    pub(crate) fn slot_index(&self) -> usize {
        self.slot as usize
    }

    pub(crate) fn encode_capability(&self) -> i64 {
        wings_abi::encode_capability(self.scheduler, self.slot, self.generation)
            .expect("valid test pid capability")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerSnapshot {
    pub owner: Option<usize>,
    pub last_worker: Option<usize>,
    pub migrations: u64,
    pub queued: usize,
    pub stopping: bool,
    pub execution: Option<ExecutionSnapshot>,
    pub committed_state: Option<i64>,
    pub resources: Resources,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchedulerExitReason {
    Managed(ExecutionFault),
    ExecutionControl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SchedulerExitSnapshot {
    pub pid: SchedulerPid,
    pub worker: usize,
    pub reason: SchedulerExitReason,
    pub execution: Option<ExecutionSnapshot>,
    pub state_type: wings_abi::ValueType,
    pub committed_state: Option<i64>,
    pub byte_state: Option<crate::ByteStateSnapshot>,
    pub queued: usize,
    pub resources_before_cleanup: Resources,
    handler: [u8; 256],
    handler_len: usize,
}

impl SchedulerExitSnapshot {
    pub fn handler(&self) -> &str {
        std::str::from_utf8(&self.handler[..self.handler_len]).expect("validated handler name")
    }
}

pub struct Scheduler {
    handle: SchedulerHandle,
    threads: Vec<JoinHandle<()>>,
    _shared_timer: crate::timer::SharedDeadlineTimer,
    _threads_charge: Reservation,
}

pub(crate) struct Shared {
    state: Mutex<State>,
    pub(crate) clock: Arc<clock::SchedulerClock>,
    pub(crate) trace: Option<trace::TraceLog>,
    slot_pool: Arc<slot_pool::SlotPool>,
    run_queues: Arc<ready::RunQueues>,
    timers: timing_wheel::TimerHub,
    requests: Arc<requests::RequestHub>,
    deferred_replies: Arc<deferred_replies::DeferredReplyTable>,
    registered_modules: std::sync::RwLock<Option<Arc<[ScalarModule]>>>,
    actor_policies: std::sync::RwLock<Vec<(ScalarModule, ActorSpawnPolicy)>>,
    fast_slots: lazy_table::LazyTable<FastSlot>,
    tenant: ResourceAccount,
    replies: Arc<ReplyTable>,
    config: SchedulerConfig,
    identity: u64,
    observations: Box<[yields::WorkerObservation]>,
    slice_observations: Box<[slices::WorkerSliceObservation]>,
    lock_observations: Box<[locks::WorkerLockObservation]>,
    contention_observation: Option<Arc<locks::LockContentionObservation>>,
    fault_log: crate::telemetry::FaultLog,
    /// Backlog of every mailbox, summed in O(shards) for `metrics()`.
    queue_gauge: Arc<queue_gauge::QueueGauge>,
    mailbox_shared: Arc<mailbox::MailboxShared>,
    /// Sampled execution-slice and schedule-delay histograms.
    latency: crate::latency::SchedulerLatency,
    /// Sampled execution time of each actor handler.
    handler_latency: handler_latency::HandlerLatency,
    host_capabilities: crate::HostCapabilityRegistry,
    async_driver: crate::host::async_driver::AsyncDriver,
    default_capability_grant: std::sync::RwLock<crate::CapabilityGrant>,
    suspended_steal: Box<[Mutex<std::collections::VecDeque<run::Running>>]>,
    suspended_steal_count: AtomicUsize,
    _charge: Reservation,
}

pub(crate) struct State {
    closed: bool,
    published_signals: u32,
    last_exit: Option<SchedulerExitSnapshot>,
    modules: Option<(Arc<[ScalarModule]>, Reservation)>,
    slots: lazy_table::LazyTable<Slot>,
    actor_meta: std::collections::HashMap<u32, ActorMeta>,
    slot_pool: Arc<slot_pool::SlotPool>,
    requests: Arc<requests::RequestHub>,
    monitors: MonitorArena,
    sup_tree: sup_tree::SupTree,
    recent_exits: [(i64, i64); 32],
    recent_exit_cursor: usize,
    run_queues: Arc<ready::RunQueues>,
    clock: Arc<clock::SchedulerClock>,
}

impl Scheduler {
    pub fn new(tenant: &ResourceAccount, config: SchedulerConfig) -> Result<Self, String> {
        Self::new_with_stack_check(tenant, config, crate::native::stack::check_worker_current)
    }

    fn prepare(tenant: &ResourceAccount, config: SchedulerConfig) -> Result<Self, String> {
        if tenant.level() != ResourceLevel::Tenant
            || !(1..=16).contains(&config.workers)
            || !(1..=8).contains(&config.io_workers)
            || !(1..=MAX_ACTORS).contains(&config.capacity)
            || !(1..=MAX_REQUESTS).contains(&config.requests)
            || config.slice_steps == 0
            || config.quantum.is_zero()
            || config.quantum > Duration::from_secs(1)
            || config.yield_samples > 65536
            || config.slice_samples > 65536
            || config.max_timers == 0
            || config.max_monitors == 0
        {
            return Err(format!(
                "scheduler requires a tenant, 1..=16 workers, 1..=8 I/O workers, 1..={MAX_ACTORS} actor slots, 1..={MAX_REQUESTS} request slots, nonzero bounded slices, 0..=65536 yield/slice samples per worker and nonzero timer/monitor ceilings"
            ));
        }
        let bytes = std::mem::size_of::<Shared>()
            + queue_gauge::QueueGauge::ALLOCATION_BYTES
            + std::mem::size_of::<slot_pool::SlotPool>()
            + slot_pool::SlotPool::accounting_bytes(config.capacity)
            + std::mem::size_of::<ready::RunQueues>()
            + lazy_table::LazyTable::<Slot>::directory_bytes(config.capacity)
            + lazy_table::LazyTable::<FastSlot>::directory_bytes(config.capacity)
            + requests::RequestHub::accounting_bytes(config.requests, config.workers)
            + config.workers * std::mem::size_of::<ready::WorkerRunQueue>()
            + if config.yield_samples == 0 {
                0
            } else {
                config.workers * std::mem::size_of::<yields::WorkerObservation>()
            }
            + if config.lock_statistics {
                config.workers * std::mem::size_of::<locks::WorkerLockObservation>()
                    + std::mem::size_of::<locks::LockContentionObservation>()
                    + 2 * std::mem::size_of::<usize>()
            } else {
                0
            }
            + if config.slice_samples == 0 {
                0
            } else {
                config.workers * std::mem::size_of::<slices::WorkerSliceObservation>()
            }
            + 256usize.max(crate::native::sync::shared_bytes(1, 1));
        let charge = tenant.reserve(Resources {
            bytes: bytes as u64,
            ..Resources::default()
        })?;
        let local_slots = config
            .capacity
            .min(MAX_SUSPENDED_PER_WORKER)
            .next_power_of_two();
        let thread_bytes = config.workers
            * (THREAD_STACK + 65536 + local_slots * std::mem::size_of::<Option<run::Running>>());
        let network_pools = usize::from(config.drivers.network.is_some())
            + usize::from(config.drivers.inbound.is_some());
        let thread_bytes = thread_bytes + network_pools * (config.io_workers - 1) * THREAD_STACK;
        let threads_charge = tenant.reserve(Resources {
            bytes: thread_bytes as u64,
            ..Resources::default()
        })?;
        let identity = next_identity(&NEXT_SCHEDULER)?;
        let contention_observation = config
            .lock_statistics
            .then(|| Arc::new(locks::LockContentionObservation::default()));
        let mut observations = Vec::new();
        if config.yield_samples != 0 {
            observations
                .try_reserve_exact(config.workers)
                .map_err(|error| error.to_string())?;
            if observations.capacity() != config.workers {
                return Err("allocator changed scheduler observer capacity".into());
            }
            for _ in 0..config.workers {
                observations.push(yields::WorkerObservation::new(
                    tenant,
                    config.yield_samples,
                )?);
            }
        }
        let mut slice_observations = Vec::new();
        if config.slice_samples != 0 {
            slice_observations
                .try_reserve_exact(config.workers)
                .map_err(|_| "scheduler slice observer allocation failed")?;
            if slice_observations.capacity() != config.workers {
                return Err("allocator changed scheduler slice observer capacity".into());
            }
            for _ in 0..config.workers {
                slice_observations.push(slices::WorkerSliceObservation::new(
                    tenant,
                    config.slice_samples,
                )?);
            }
        }
        let clock = Arc::new(clock::SchedulerClock::new(config.virtual_time));
        let trace =
            (config.trace_capacity != 0).then(|| trace::TraceLog::new(config.trace_capacity));
        let run_queues = ready::RunQueues::with_clock(config.workers, clock.clone())?;
        let timers = timing_wheel::TimerHub::with_epoch(config.workers, clock.epoch())?;
        let requests = requests::RequestHub::with_clock(
            tenant,
            config.requests,
            config.workers,
            clock.clone(),
        )?;
        let slot_pool = Arc::new(slot_pool::SlotPool::new(tenant, config.capacity)?);
        let replies = ReplyTable::new_with_trace(tenant, config.requests, config.request_trace)?;
        let queue_gauge = queue_gauge::QueueGauge::new();
        let mailbox_shared = Arc::new(mailbox::MailboxShared {
            scheduler_id: identity,
            replies: replies.clone(),
            gauge: queue_gauge.clone(),
            slot_pool: slot_pool.clone(),
            contention_observation: contention_observation.clone(),
        });
        let host_capabilities = config
            .drivers
            .clock
            .map_or_else(crate::HostCapabilityRegistry::new, |create| create());
        if config.virtual_time && host_capabilities.contains("clock.monotonic_ms") {
            let virtual_clock = clock.clone();
            host_capabilities.register(Arc::new(
                crate::host::hostcall::VirtualMonotonicClock::new(move || {
                    virtual_clock.elapsed_ms().min(i64::MAX as u64) as i64
                }),
            ));
        }
        let shared = Arc::new(Shared {
            state: crate::native::sync::mutex(State {
                closed: false,
                published_signals: 0,
                last_exit: None,
                modules: None,
                slots: lazy_table::LazyTable::new(tenant, config.capacity, || Slot {
                    generation: 1,
                    creating: false,
                    actor: None,
                })?,
                actor_meta: std::collections::HashMap::new(),
                slot_pool: slot_pool.clone(),
                requests: requests.clone(),
                monitors: MonitorArena::new(),
                sup_tree: sup_tree::SupTree::new(),
                recent_exits: [(0, 0); 32],
                recent_exit_cursor: 0,
                run_queues: run_queues.clone(),
                clock: clock.clone(),
            }),
            clock,
            trace,
            slot_pool,
            run_queues,
            timers,
            requests,
            deferred_replies: deferred_replies::DeferredReplyTable::new(config.requests),
            registered_modules: std::sync::RwLock::new(None),
            actor_policies: std::sync::RwLock::new(Vec::new()),
            fast_slots: lazy_table::LazyTable::new(tenant, config.capacity, FastSlot::default)?,
            tenant: tenant.clone(),
            replies,
            config,
            identity,
            observations: observations.into_boxed_slice(),
            slice_observations: slice_observations.into_boxed_slice(),
            lock_observations: storage(
                if config.lock_statistics {
                    config.workers
                } else {
                    0
                },
                || {
                    let observer = locks::WorkerLockObservation::default();
                    observer.set_sample_stride(config.lock_statistics_sample_stride);
                    observer
                },
            )?,
            contention_observation,
            fault_log: crate::telemetry::FaultLog::default(),
            queue_gauge,
            mailbox_shared,
            latency: crate::latency::SchedulerLatency::default(),
            handler_latency: handler_latency::HandlerLatency::new(config.workers),
            host_capabilities,
            async_driver: crate::host::async_driver::AsyncDriver::configured(
                crate::AsyncDriverConfig {
                    io_workers: config.io_workers,
                    inbound_max_sockets: config.inbound_max_sockets,
                    ..crate::AsyncDriverConfig::default()
                },
                config.drivers.network,
                config.drivers.inbound,
            ),
            default_capability_grant: std::sync::RwLock::new(crate::CapabilityGrant::default()),
            suspended_steal: (0..config.workers.max(1))
                .map(|_| crate::native::sync::mutex(std::collections::VecDeque::new()))
                .collect(),
            suspended_steal_count: AtomicUsize::new(0),
            _charge: charge,
        });
        let shared_timer = crate::timer::SharedDeadlineTimer::new(tenant, config.workers)?;
        Ok(Self {
            handle: SchedulerHandle::new(shared),
            threads: Vec::new(),
            _shared_timer: shared_timer,
            _threads_charge: threads_charge,
        })
    }

    pub fn handle(&self) -> SchedulerHandle {
        self.handle.clone()
    }
}

impl Drop for Scheduler {
    fn drop(&mut self) {
        self.handle.shared.close();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
        let mut state = self
            .handle
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut index = 0;
        while index < state.slots.len() {
            if state.slots.get(index).is_none() {
                index = (index | (lazy_table::LAZY_SEGMENT_LEN - 1)) + 1;
                continue;
            }
            if let Some(fast) = self.handle.shared.fast_slots.get(index) {
                fast.clear(self.handle.shared.fast_slot_contention());
            }
            let actor = state.slots[index].actor.take();
            let mut meta = state.actor_meta.remove(&(index as u32));
            if let Some(actor_ref) = actor.as_ref() {
                actor_ref.mailbox.retire_clear();
            }
            if let Some(publisher) = meta.as_mut().and_then(|m| m.termination.as_mut()) {
                publisher.set(SchedulerTermination::Closed);
            }
            state.slots[index].creating = false;
            index += 1;
            if actor.is_none() && meta.is_none() {
                continue;
            }
            drop(state);
            drop(actor);
            drop(meta);
            state = self
                .handle
                .shared
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
        }
        self.handle.shared.slot_pool.clear_all_live();
        let mut timers = self.handle.shared.timers.clear_all();
        let mut monitors = {
            let st = &mut *state;
            st.monitors.drain_all(&mut st.slots)
        };
        let sup_nodes = state.sup_tree.drain_all();
        state.requests.clear_all();
        let deferred = self.handle.shared.deferred_replies.drain_all();
        drop(state);
        for mut entry in deferred {
            entry.reply.abandon_external(&self.handle.shared.replies);
        }
        drop(sup_nodes);
        clear_timers(&mut timers);
        clear_monitors(&mut monitors);
        *self
            .handle
            .shared
            .registered_modules
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.handle
            .shared
            .actor_policies
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let mut state = self
            .handle
            .shared
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.modules = None;
    }
}

pub(crate) use effect_target::EffectSendTarget;
use effect_target::{next_identity, storage};
