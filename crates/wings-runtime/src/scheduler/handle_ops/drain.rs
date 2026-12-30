use super::*;

impl SchedulerHandle {
    /// Exact backlog by walking every live mailbox. O(live actors): used only
    /// where a wrong answer would end a `drain()` early.
    pub(in crate::scheduler) fn queued_count(&self) -> usize {
        let live_actors = self.shared.slot_pool.live_count();
        if live_actors == 0 || self.shared.tenant.used().messages == 0 {
            0
        } else {
            let mut queued = 0usize;
            self.shared.slot_pool.for_each_activated_live_slot(|slot| {
                let generation = self.shared.slot_pool.generation(slot);
                if let Some(entry) = self.shared.fast_slots.get(slot)
                    && let Some(count) = entry.with_mailbox(
                        generation,
                        self.shared.fast_slot_contention(),
                        |mailbox| mailbox.queued(),
                    )
                {
                    queued = queued.saturating_add(count);
                }
            });
            queued
        }
    }

    fn latencies(&self) -> crate::telemetry::SchedulerLatencies {
        let (ask_lifecycle, ask_timeout_lag) = self.shared.requests.latency_snapshots();
        crate::telemetry::SchedulerLatencies {
            ask_lifecycle,
            ask_timeout_lag,
            execution_slice: self.shared.latency.execution_slice.snapshot(),
            schedule_delay: self.shared.latency.schedule_delay.snapshot(),
            gc_pause: self.shared.latency.gc_pause.snapshot(),
        }
    }

    pub fn metrics(&self) -> crate::SchedulerMetrics {
        let closed = self.shared.run_queues.closed.load(Ordering::Acquire);
        let live_actors = self.shared.slot_pool.live_count();
        let queued_messages = self.shared.queue_gauge.total();
        let delivered = self.shared.requests.delivered_totals();
        let alloc = crate::global_allocator_stats();
        let rss = crate::sample_process_memory().map(|m| m.resident_bytes);
        crate::SchedulerMetrics {
            reactor_wake_writes: self.shared.replies.wake_writes(),
            workers: self.shared.run_queues.worker_count(),
            draining: self.shared.run_queues.draining.load(Ordering::Acquire),
            closed,
            live_actors,
            active_actors: self.shared.run_queues.total_active()
                + self.shared.suspended_steal_count.load(Ordering::Acquire),
            queued_messages,
            host_io_inflight: self.shared.async_driver.inflight(),
            outbound_tcp_denied: self.shared.async_driver.outbound_tcp_denied(),
            completed_messages: self.shared.run_queues.total_completed(),
            failed_messages: self.shared.run_queues.total_failed(),
            rejected_messages: self.shared.run_queues.total_rejected(),
            rejections: self.shared.run_queues.rejection_metrics(),
            ingress_replies_active: self.shared.replies.active_count(),
            requests_active: self.shared.requests.pending_count(),
            requests_ready: self.shared.requests.ready_count(),
            requests_replied: delivered[0],
            requests_timed_out: delivered[1],
            requests_cancelled: delivered[2],
            requests_failed: delivered[3],
            timers_pending: self.shared.timers.pending_count(),
            latencies: self.latencies(),
            handlers: self.shared.handler_latency.snapshot(),
            fault_reports_recorded: self.shared.fault_log.total(),
            allocator_requested_bytes: alloc.requested_bytes,
            allocator_usable_bytes: alloc.usable_bytes,
            allocator_slack_bytes: alloc.fragmentation_bytes,
            process_rss_bytes: rss,
        }
    }

    pub fn begin_drain(&self) {
        self.shared
            .run_queues
            .draining
            .store(true, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn has_pending_hamt_cleanup(&self) -> bool {
        self.shared.hamt_reaper.has_pending()
    }

    pub fn is_draining(&self) -> bool {
        self.shared.run_queues.draining.load(Ordering::Acquire)
    }

    /// Waits for admitted work. Calls racing with `begin_drain` must be
    /// quiesced by the caller before waiting for drain to finish.
    pub fn drain(&self, timeout: Duration) -> crate::DrainReport {
        self.begin_drain();
        let started = Instant::now();
        let deadline = started.checked_add(timeout);
        loop {
            let queues = &self.shared.run_queues;
            let before = (queues.total_completed(), queues.total_failed());
            let remaining_monitor_notifications = self.shared.lock().monitors.pending_count();
            let remaining_timers = self.shared.timers.pending_count();
            let remaining_requests = self.shared.requests.pending_count();
            let remaining_host_io = self.shared.async_driver.inflight();
            let remaining_deferred_replies = self.shared.deferred_replies.pending_count();
            let remaining_active = self.shared.active_for_drain();
            // The exact mailbox scan is O(live actors), so run it only once
            // every cheaper condition already holds.
            let others_idle = remaining_active == 0
                && remaining_timers == 0
                && remaining_requests == 0
                && remaining_host_io == 0
                && remaining_deferred_replies == 0
                && remaining_monitor_notifications == 0
                && !self.shared.hamt_reaper.has_pending();
            let remaining_queued = if others_idle || deadline.is_some_and(|l| Instant::now() >= l) {
                self.queued_count()
            } else {
                0
            };
            // Re-check `active_for_drain()` after scanning mailboxes: a worker
            // may have claimed a queued actor between the initial active check
            // and `queued_count()`, leaving `queued == 0` while the actor is
            // still running and `(completed, failed)` has not incremented yet.
            let drained = others_idle
                && remaining_queued == 0
                && self.shared.active_for_drain() == 0
                && !self.shared.hamt_reaper.has_pending_seqcst()
                && before == (queues.total_completed(), queues.total_failed());
            if drained || deadline.is_none_or(|limit| Instant::now() >= limit) {
                return crate::DrainReport {
                    drained,
                    elapsed_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                    remaining_active,
                    remaining_queued,
                    remaining_timers,
                    remaining_requests,
                    remaining_host_io,
                    remaining_deferred_replies,
                    remaining_monitor_notifications,
                };
            }
            let remaining = deadline
                .map(|limit| limit.saturating_duration_since(Instant::now()))
                .unwrap_or_default();
            self.shared
                .run_queues
                .wait_drain_tick(remaining.min(Duration::from_millis(5)));
        }
    }

    pub fn recent_faults(&self) -> Vec<crate::FaultReport> {
        self.shared.fault_log.snapshot()
    }

    /// Returns cumulative `RequestHub::retire_actor` scan and shard-lock wait counters.
    pub fn retire_probe_stats(&self) -> crate::RetireProbeStats {
        self.shared.requests.retire_probe_stats()
    }
}
