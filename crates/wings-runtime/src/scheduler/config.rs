use super::*;

/// Per-actor-type configuration applied on spawn and restart (`None` uses bounded defaults).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ActorSpawnPolicy {
    pub heap_records: Option<usize>,
    pub limits: Option<Resources>,
    /// Optional outbound TCP allowlist narrowed against the deployment ceiling.
    /// Narrowing can only intersect with, never widen, the scheduler policy.
    pub outbound_tcp_policy: Option<crate::OutboundTcpPolicy>,
}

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
    /// Scheduler-wide `send_after` timer ceiling.
    pub max_timers: usize,
    /// Scheduler-wide live `monitor` ceiling.
    pub max_monitors: usize,
    /// Scheduler-wide socket limit for `io.tcp.listen`, including listeners.
    pub inbound_max_sockets: usize,
    /// Opt-in diagnostic tracing for selected external requests (disabled by default).
    pub request_trace: Option<crate::RequestTraceConfig>,
    /// Test-mode virtual clock advancing only via `SchedulerHandle::advance_time`.
    pub virtual_time: bool,
    /// Bounded deterministic trace capacity (`0` disables recording).
    pub trace_capacity: usize,
    /// Cross-actor message node and byte budget (`tell`, `ask`, reply, `spawn`).
    pub transfer_budget: crate::MessageTransferBudget,
    /// Optional deterministic seed for `map<str, V>` string-key SipHash-1-3.
    /// `None` uses the process-wide randomly seeded key.
    pub map_hash_seed: Option<u64>,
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
            transfer_budget: crate::MessageTransferBudget::default(),
            map_hash_seed: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SchedulerPid {
    pub(super) scheduler: u64,
    pub(super) slot: u32,
    pub(super) generation: u32,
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
    pub(super) handler: [u8; 256],
    pub(super) handler_len: usize,
}

impl SchedulerExitSnapshot {
    pub fn handler(&self) -> &str {
        std::str::from_utf8(&self.handler[..self.handler_len]).expect("validated handler name")
    }
}
