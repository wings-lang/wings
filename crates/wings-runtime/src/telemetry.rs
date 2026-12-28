use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::ExecutionFault;
use crate::latency::HistogramSnapshot;

pub const MAX_FAULT_REPORTS: usize = 64;
pub const RUNTIME_INFO_SCHEMA_VERSION: u32 = 1;

/// Latency histograms, in power-of-two nanosecond buckets (the first holds
/// everything up to 256 ns). Execution slices and schedule delays are sampled
/// (one event in 64 and one in 16); the others record every event.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerLatencies {
    /// A request made by `.ask`, from the call until its completion (reply,
    /// timeout, cancel or failure) is queued for the owner.
    pub ask_lifecycle: HistogramSnapshot,
    /// How long past its deadline a request was when it was timed out.
    pub ask_timeout_lag: HistogramSnapshot,
    /// A worker running one actor's handler: a fast-path message or one
    /// preemption slice of a longer handler.
    pub execution_slice: HistogramSnapshot,
    /// An actor going from idle to runnable until a worker claims it. This is
    /// how long the message that woke the actor waited in its mailbox, which
    /// is the only queue wait recorded: timing every message would put a clock
    /// read on the per-message path, and stamping a sampled subset cost 5 to
    /// 9% of message throughput in the closed-loop probe.
    pub schedule_delay: HistogramSnapshot,
    /// A garbage collection as seen by the actor. Process-wide, like the
    /// allocator counters.
    pub gc_pause: HistogramSnapshot,
}

/// Breakdown of `rejected_messages` by admission failure cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RejectionMetrics {
    pub draining: u64,
    pub request_table_full: u64,
    pub runtime_quota: u64,
    pub tenant_quota: u64,
    pub process_quota: u64,
    pub quota_bytes: u64,
    pub quota_processes: u64,
    pub quota_messages: u64,
    pub quota_requests: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchedulerMetrics {
    pub reactor_wake_writes: u64,
    pub workers: usize,
    pub draining: bool,
    pub closed: bool,
    pub live_actors: usize,
    pub active_actors: usize,
    pub queued_messages: usize,
    /// Admitted asynchronous host I/O jobs that have not yet exited the driver
    /// (queued, executing, or cancelled while a native callback is still
    /// unwinding). Incremented on driver admission and decremented when the
    /// driver finishes or drops a queued job.
    pub host_io_inflight: usize,
    /// Outbound `io.tcp` connections blocked by the configured `OutboundTcpPolicy`.
    pub outbound_tcp_denied: u64,
    pub completed_messages: u64,
    pub failed_messages: u64,
    pub rejected_messages: u64,
    pub rejections: RejectionMetrics,
    /// External ingress reply slots currently occupied (`ReplyTable`).
    /// Distinct from in-language `.ask` slots (`requests_active` / `requests_ready`).
    pub ingress_replies_active: usize,
    /// In-language `.ask` requests currently pending (`RequestHub`).
    pub requests_active: usize,
    /// Pending requests whose outcome is set and awaits owner delivery.
    pub requests_ready: usize,
    pub requests_replied: u64,
    pub requests_timed_out: u64,
    pub requests_cancelled: u64,
    pub requests_failed: u64,
    pub timers_pending: usize,
    pub latencies: SchedulerLatencies,
    /// Sampled execution time per actor handler.
    pub handlers: Vec<crate::HandlerLatencySnapshot>,
    pub fault_reports_recorded: u64,
    pub allocator_requested_bytes: u64,
    pub allocator_usable_bytes: u64,
    pub allocator_slack_bytes: u64,
    pub process_rss_bytes: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainReport {
    pub drained: bool,
    pub elapsed_ms: u64,
    pub remaining_active: usize,
    pub remaining_queued: usize,
    pub remaining_timers: usize,
    pub remaining_requests: usize,
    pub remaining_host_io: usize,
    pub remaining_deferred_replies: usize,
    pub remaining_monitor_notifications: usize,
}

/// One managed call frame in a fault report, innermost first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultFrame {
    pub function: String,
    pub source_line: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FaultReport {
    pub pid_slot: u32,
    pub pid_generation: u32,
    pub actor: String,
    pub handler: Option<String>,
    pub source_line: Option<u32>,
    /// Managed frames active at the fault, innermost first. Includes the
    /// handler when the failure occurred inside it or a callee.
    pub call_stack: Vec<FaultFrame>,
    pub reason: String,
    pub fault: Option<String>,
    pub steps_consumed: u64,
    pub max_steps: u64,
    pub heap_allocated: Option<usize>,
    pub heap_collections: Option<u64>,
    pub elapsed_ms: u64,
}

/// Shared admin `/info` snapshot schema produced by `wings-runtime serve`
/// and strictly validated by `wings-runtime inspect`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfoSnapshot {
    pub schema_version: u32,
    pub version: String,
    pub draining: bool,
    pub metrics: SchedulerMetrics,
    pub fault_count: usize,
    pub recent_faults: Vec<FaultReport>,
}

impl RuntimeInfoSnapshot {
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != RUNTIME_INFO_SCHEMA_VERSION {
            return Err(format!(
                "unsupported /info schema_version {} (expected {RUNTIME_INFO_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.version.trim().is_empty() {
            return Err("/info snapshot has empty version".into());
        }
        if self.draining != self.metrics.draining {
            return Err(format!(
                "/info draining ({}) disagrees with metrics.draining ({})",
                self.draining, self.metrics.draining
            ));
        }
        if self.fault_count != self.recent_faults.len() {
            return Err(format!(
                "/info fault_count ({}) does not match recent_faults length ({})",
                self.fault_count,
                self.recent_faults.len()
            ));
        }
        for (name, hist) in [
            ("ask_lifecycle", &self.metrics.latencies.ask_lifecycle),
            ("ask_timeout_lag", &self.metrics.latencies.ask_timeout_lag),
            ("execution_slice", &self.metrics.latencies.execution_slice),
            ("schedule_delay", &self.metrics.latencies.schedule_delay),
            ("gc_pause", &self.metrics.latencies.gc_pause),
        ] {
            if hist.buckets.len() != crate::latency::BUCKETS {
                return Err(format!(
                    "/info latency histogram '{name}' has {} buckets (expected {})",
                    hist.buckets.len(),
                    crate::latency::BUCKETS
                ));
            }
            let sum: u64 = hist.buckets.iter().copied().sum();
            if sum != hist.count {
                return Err(format!(
                    "/info latency histogram '{name}' bucket sum ({sum}) does not match count ({})",
                    hist.count
                ));
            }
        }
        Ok(())
    }
}

pub(crate) struct FaultReportInput {
    pub(crate) pid_slot: u32,
    pub(crate) pid_generation: u32,
    pub(crate) actor: String,
    pub(crate) handler: Option<String>,
    pub(crate) source_line: Option<u32>,
    pub(crate) call_stack: Vec<FaultFrame>,
    pub(crate) reason: String,
    pub(crate) fault: Option<ExecutionFault>,
    pub(crate) steps_consumed: u64,
    pub(crate) max_steps: u64,
    pub(crate) heap_allocated: Option<usize>,
    pub(crate) heap_collections: Option<u64>,
    pub(crate) elapsed_ms: u64,
}

impl FaultReport {
    pub(crate) fn new(input: FaultReportInput) -> Self {
        Self {
            pid_slot: input.pid_slot,
            pid_generation: input.pid_generation,
            actor: input.actor,
            handler: input.handler,
            source_line: input.source_line,
            call_stack: input.call_stack,
            reason: input.reason,
            fault: input.fault.map(|f| format!("{f:?}")),
            steps_consumed: input.steps_consumed,
            max_steps: input.max_steps,
            heap_allocated: input.heap_allocated,
            heap_collections: input.heap_collections,
            elapsed_ms: input.elapsed_ms,
        }
    }
}

pub(crate) struct FaultLog {
    entries: Mutex<VecDeque<FaultReport>>,
    total: AtomicU64,
}

impl Default for FaultLog {
    fn default() -> Self {
        Self {
            entries: Mutex::new(VecDeque::with_capacity(MAX_FAULT_REPORTS)),
            total: AtomicU64::new(0),
        }
    }
}

impl FaultLog {
    pub(crate) fn record(&self, report: FaultReport) {
        self.total.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut guard) = self.entries.lock() {
            if guard.len() == MAX_FAULT_REPORTS {
                guard.pop_front();
            }
            guard.push_back(report);
        }
    }

    pub(crate) fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    pub(crate) fn snapshot(&self) -> Vec<FaultReport> {
        self.entries
            .lock()
            .map(|guard| guard.iter().cloned().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metrics_json_includes_counters_histograms_and_handler_samples() {
        let metrics = SchedulerMetrics {
            reactor_wake_writes: 2,
            workers: 4,
            draining: false,
            closed: false,
            live_actors: 12,
            active_actors: 2,
            queued_messages: 5,
            host_io_inflight: 1,
            outbound_tcp_denied: 2,
            completed_messages: 100,
            failed_messages: 1,
            rejected_messages: 3,
            rejections: RejectionMetrics {
                draining: 1,
                request_table_full: 1,
                process_quota: 1,
                quota_messages: 1,
                ..RejectionMetrics::default()
            },
            ingress_replies_active: 3,
            requests_active: 7,
            requests_ready: 1,
            requests_replied: 20,
            requests_timed_out: 4,
            requests_cancelled: 2,
            requests_failed: 1,
            timers_pending: 6,
            latencies: SchedulerLatencies::default(),
            handlers: vec![crate::HandlerLatencySnapshot {
                actor: "Counter".into(),
                handler: "inc".into(),
                samples: 3,
                sum_ns: 3000,
                max_ns: 2000,
            }],
            fault_reports_recorded: 1,
            allocator_requested_bytes: 1024,
            allocator_usable_bytes: 1280,
            allocator_slack_bytes: 256,
            process_rss_bytes: Some(4096),
        };
        let snapshot = serde_json::to_value(&metrics).unwrap();
        assert_eq!(snapshot["reactor_wake_writes"], 2);
        assert_eq!(snapshot["workers"], 4);
        assert_eq!(snapshot["host_io_inflight"], 1);
        assert_eq!(snapshot["outbound_tcp_denied"], 2);
        assert_eq!(snapshot["completed_messages"], 100);
        assert_eq!(snapshot["rejected_messages"], 3);
        assert_eq!(snapshot["rejections"]["draining"], 1);
        assert_eq!(snapshot["rejections"]["request_table_full"], 1);
        assert_eq!(snapshot["rejections"]["process_quota"], 1);
        assert_eq!(snapshot["rejections"]["quota_messages"], 1);
        assert_eq!(snapshot["ingress_replies_active"], 3);
        assert_eq!(snapshot["requests_active"], 7);
        assert_eq!(snapshot["requests_timed_out"], 4);
        assert_eq!(snapshot["timers_pending"], 6);
        for name in [
            "ask_lifecycle",
            "ask_timeout_lag",
            "execution_slice",
            "schedule_delay",
            "gc_pause",
        ] {
            let histogram = &snapshot["latencies"][name];
            assert!(histogram["buckets"].is_array(), "{name}");
            assert_eq!(histogram["count"], 0, "{name}");
            assert_eq!(histogram["sum_ns"], 0, "{name}");
            assert_eq!(histogram["max_ns"], 0, "{name}");
        }
        assert_eq!(snapshot["handlers"][0]["actor"], "Counter");
        assert_eq!(snapshot["handlers"][0]["handler"], "inc");
        assert_eq!(snapshot["handlers"][0]["samples"], 3);
        assert_eq!(snapshot["process_rss_bytes"], 4096);
    }

    #[test]
    fn fault_log_is_bounded_and_tracks_total_count() {
        let log = FaultLog::default();
        for i in 0..(MAX_FAULT_REPORTS + 10) {
            log.record(FaultReport::new(FaultReportInput {
                pid_slot: 0,
                pid_generation: 1,
                actor: "Counter".into(),
                handler: Some("Add".into()),
                source_line: Some(12),
                call_stack: vec![FaultFrame {
                    function: "Add".into(),
                    source_line: Some(12),
                }],
                reason: format!("err-{i}"),
                fault: Some(ExecutionFault::Overflow),
                steps_consumed: 10,
                max_steps: 100,
                heap_allocated: Some(2),
                heap_collections: Some(0),
                elapsed_ms: i as u64,
            }));
        }
        assert_eq!(log.total(), (MAX_FAULT_REPORTS + 10) as u64);
        let snap = log.snapshot();
        assert_eq!(snap.len(), MAX_FAULT_REPORTS);
        assert_eq!(snap.first().unwrap().reason, "err-10");
        assert_eq!(snap.first().unwrap().source_line, Some(12));
        assert_eq!(
            snap.first().unwrap().call_stack,
            vec![FaultFrame {
                function: "Add".into(),
                source_line: Some(12),
            }]
        );
    }
}
