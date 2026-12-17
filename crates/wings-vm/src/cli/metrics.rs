use crate::{HistogramSnapshot, SchedulerMetrics, latency::bucket_bound_ns};
use std::fmt::Write as _;

pub fn prometheus(snapshot: &SchedulerMetrics) -> String {
    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "# TYPE wings_vm_workers gauge");
    let _ = writeln!(out, "wings_vm_workers {}", snapshot.workers);
    let _ = writeln!(out, "# TYPE wings_vm_reactor_wake_writes_total counter");
    let _ = writeln!(
        out,
        "wings_vm_reactor_wake_writes_total {}",
        snapshot.reactor_wake_writes
    );
    let _ = writeln!(out, "# TYPE wings_vm_draining gauge");
    let _ = writeln!(out, "wings_vm_draining {}", u8::from(snapshot.draining));
    let _ = writeln!(out, "# TYPE wings_vm_closed gauge");
    let _ = writeln!(out, "wings_vm_closed {}", u8::from(snapshot.closed));
    let _ = writeln!(out, "# TYPE wings_vm_live_actors gauge");
    let _ = writeln!(out, "wings_vm_live_actors {}", snapshot.live_actors);
    let _ = writeln!(out, "# TYPE wings_vm_active_actors gauge");
    let _ = writeln!(out, "wings_vm_active_actors {}", snapshot.active_actors);
    let _ = writeln!(out, "# TYPE wings_vm_queued_messages gauge");
    let _ = writeln!(out, "wings_vm_queued_messages {}", snapshot.queued_messages);
    let _ = writeln!(out, "# TYPE wings_vm_completed_messages_total counter");
    let _ = writeln!(
        out,
        "wings_vm_completed_messages_total {}",
        snapshot.completed_messages
    );
    let _ = writeln!(out, "# TYPE wings_vm_failed_messages_total counter");
    let _ = writeln!(
        out,
        "wings_vm_failed_messages_total {}",
        snapshot.failed_messages
    );
    let _ = writeln!(out, "# TYPE wings_vm_rejected_messages_total counter");
    let _ = writeln!(
        out,
        "wings_vm_rejected_messages_total {}",
        snapshot.rejected_messages
    );
    let _ = writeln!(out, "# TYPE wings_vm_requests_active gauge");
    let _ = writeln!(out, "wings_vm_requests_active {}", snapshot.requests_active);
    let _ = writeln!(out, "# TYPE wings_vm_requests_ready gauge");
    let _ = writeln!(out, "wings_vm_requests_ready {}", snapshot.requests_ready);
    let _ = writeln!(out, "# TYPE wings_vm_requests_completed_total counter");
    for (outcome, total) in [
        ("replied", snapshot.requests_replied),
        ("timed_out", snapshot.requests_timed_out),
        ("cancelled", snapshot.requests_cancelled),
        ("failed", snapshot.requests_failed),
    ] {
        let _ = writeln!(
            out,
            "wings_vm_requests_completed_total{{outcome=\"{outcome}\"}} {total}"
        );
    }
    let _ = writeln!(out, "# TYPE wings_vm_timers_pending gauge");
    let _ = writeln!(out, "wings_vm_timers_pending {}", snapshot.timers_pending);
    let _ = writeln!(out, "# TYPE wings_vm_fault_reports_total counter");
    let _ = writeln!(
        out,
        "wings_vm_fault_reports_total {}",
        snapshot.fault_reports_recorded
    );
    let _ = writeln!(out, "# TYPE wings_vm_allocator_requested_bytes gauge");
    let _ = writeln!(
        out,
        "wings_vm_allocator_requested_bytes {}",
        snapshot.allocator_requested_bytes
    );
    let _ = writeln!(out, "# TYPE wings_vm_allocator_usable_bytes gauge");
    let _ = writeln!(
        out,
        "wings_vm_allocator_usable_bytes {}",
        snapshot.allocator_usable_bytes
    );
    let _ = writeln!(out, "# TYPE wings_vm_allocator_slack_bytes gauge");
    let _ = writeln!(
        out,
        "wings_vm_allocator_slack_bytes {}",
        snapshot.allocator_slack_bytes
    );
    let latencies = &snapshot.latencies;
    latencies.ask_lifecycle.write_prometheus(
        &mut out,
        "wings_vm_ask_lifecycle_seconds",
        "Time from an .ask call until its completion is queued for the owner.",
    );
    latencies.ask_timeout_lag.write_prometheus(
        &mut out,
        "wings_vm_ask_timeout_lag_seconds",
        "How long past its deadline a request was when it was timed out.",
    );
    latencies.execution_slice.write_prometheus(
        &mut out,
        "wings_vm_execution_slice_seconds",
        "Time a worker spends running one actor handler or slice (sampled 1 in 64).",
    );
    latencies.schedule_delay.write_prometheus(
        &mut out,
        "wings_vm_schedule_delay_seconds",
        "Time from an actor becoming runnable until a worker claims it (sampled 1 in 16).",
    );
    if !snapshot.handlers.is_empty() {
        let _ = writeln!(
            out,
            "# HELP wings_vm_handler_execution_seconds Sampled handler execution time (about one call in 64)."
        );
        let _ = writeln!(out, "# TYPE wings_vm_handler_execution_seconds summary");
        for row in &snapshot.handlers {
            let labels = format!("actor=\"{}\",handler=\"{}\"", row.actor, row.handler);
            let _ = writeln!(
                out,
                "wings_vm_handler_execution_seconds_sum{{{labels}}} {:e}",
                row.sum_ns as f64 / 1e9
            );
            let _ = writeln!(
                out,
                "wings_vm_handler_execution_seconds_count{{{labels}}} {}",
                row.samples
            );
            let _ = writeln!(
                out,
                "wings_vm_handler_execution_max_seconds{{{labels}}} {:e}",
                row.max_ns as f64 / 1e9
            );
        }
    }
    latencies.gc_pause.write_prometheus(
        &mut out,
        "wings_vm_gc_pause_seconds",
        "Garbage collection duration, process-wide.",
    );
    if let Some(rss) = snapshot.process_rss_bytes {
        let _ = writeln!(out, "# TYPE wings_vm_process_rss_bytes gauge");
        let _ = writeln!(out, "wings_vm_process_rss_bytes {rss}");
    }
    out
}
impl HistogramSnapshot {
    /// Appends this histogram in Prometheus text format (seconds).
    pub(crate) fn write_prometheus(&self, out: &mut String, name: &str, help: &str) {
        let _ = writeln!(out, "# HELP {name} {help}");
        let _ = writeln!(out, "# TYPE {name} histogram");
        let mut cumulative = 0u64;
        for (index, count) in self.buckets.iter().enumerate() {
            cumulative += count;
            match bucket_bound_ns(index) {
                Some(bound) => {
                    let _ = writeln!(
                        out,
                        "{name}_bucket{{le=\"{:e}\"}} {cumulative}",
                        bound as f64 / 1e9
                    );
                }
                None => {
                    let _ = writeln!(out, "{name}_bucket{{le=\"+Inf\"}} {cumulative}");
                }
            }
        }
        let _ = writeln!(out, "{name}_sum {:e}", self.sum_ns as f64 / 1e9);
        let _ = writeln!(out, "{name}_count {}", self.count);
        let _ = writeln!(out, "# TYPE {name}_max gauge");
        let _ = writeln!(out, "{name}_max {:e}", self.max_ns as f64 / 1e9);
    }
}
