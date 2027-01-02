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

mod config;
pub use config::{
    ActorSpawnPolicy, SchedulerConfig, SchedulerExitReason, SchedulerExitSnapshot, SchedulerPid,
    SchedulerSnapshot,
};

const CHILD_DEFAULT_BYTES: u64 = 4 << 20;
const CHILD_DEFAULT_REQUESTS: u64 = 64;

const MAX_ACTORS: usize = wings_abi::MAX_ACTOR_SLOTS as usize;
/// Suspended tasks a worker can hold at once, capped by `StackPool` slots.
const MAX_SUSPENDED_PER_WORKER: usize = crate::stack_pool::MAX_STACK_POOL_SLOTS;
const MAX_REQUESTS: usize = wings_abi::MAX_REQUEST_SLOTS as usize;
// Envelopes drained per claim prefetch into the owner stash to amortize `head_atomic` stores.
const CLAIM_PREFETCH: usize = 8;
/// Default child message quota when no policy sets `limits` (clamped from parent).
const CHILD_DEFAULT_MESSAGES: u64 = 16;
/// Default child heap records when its actor type needs a heap and parent has none.
const CHILD_HEAP_RECORDS: usize = 64;
const THREAD_STACK: usize = 2 << 20;
static NEXT_SCHEDULER: AtomicU64 = AtomicU64::new(1);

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
    pub(crate) hamt_reaper: Arc<crate::heap::HamtReaper>,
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
        config.transfer_budget.validate().map_err(String::from)?;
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
        let has_network_pool = config.drivers.network.is_some() || config.drivers.inbound.is_some();
        let thread_bytes =
            thread_bytes + usize::from(has_network_pool) * (config.io_workers - 1) * THREAD_STACK;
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
            transfer_budget: config.transfer_budget,
            map_hash_seed: config
                .map_hash_seed
                .map(crate::heap::map::MapHashSeed::from_u64),
        });
        let host_capabilities = config
            .drivers
            .clock
            .map_or_else(crate::HostCapabilityRegistry::new, |create| create());
        if let Some(create_random) = config.drivers.random {
            let seed = if config.virtual_time {
                Some(config.map_hash_seed.unwrap_or(0))
            } else {
                config.map_hash_seed
            };
            host_capabilities.register(create_random(seed));
        }
        if config.virtual_time && host_capabilities.contains("clock.monotonic_ms") {
            let virtual_clock = clock.clone();
            host_capabilities.register(Arc::new(
                crate::host::hostcall::VirtualMonotonicClock::new(move || {
                    virtual_clock.elapsed_ms().min(i64::MAX as u64) as i64
                }),
            ));
        }
        let wake_queues = run_queues.clone();
        let hamt_reaper = crate::heap::HamtReaper::new(Some(Arc::new(move || {
            wake_queues.changed.wake_one_other(0);
        })));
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
            hamt_reaper,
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
        drop(state);
        self.handle.shared.hamt_reaper.drain_all();
    }
}

pub(crate) use effect_target::{EffectSendTarget, resolve_self_module_export_target};
use effect_target::{next_identity, storage};
