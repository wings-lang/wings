use super::ready::WakeSignal;
use super::*;

impl SchedulerHandle {
    /// Advances the test-mode virtual clock by `delta`, immediately harvests
    /// any newly due timers or request timeouts, and wakes workers.
    ///
    /// Returns an error when `SchedulerConfig::virtual_time` is `false`.
    pub fn advance_time(&self, delta: Duration) -> Result<u64, String> {
        let now = self.shared.clock.advance(delta)?;
        let to_ms = self.shared.clock.elapsed_ms();
        if let Some(trace) = &self.shared.trace {
            trace.record(TraceEvent::TimeAdvanced { to_ms });
        }
        self.shared.drain_due_timers(now);
        let wake = {
            let mut state = self.shared.lock();
            let wake = state.maintain(self.shared.identity);
            self.shared.publish_signal(&mut state);
            wake
        };
        wake.combine(WakeSignal::ALL)
            .fire(&self.shared.run_queues.changed);
        Ok(to_ms)
    }

    /// Advances the test-mode virtual clock directly to the earliest pending
    /// timer or request deadline. Returns the new logical time in milliseconds,
    /// or `None` when no deadline is armed. Errors outside test mode.
    pub fn advance_to_next_deadline(&self) -> Result<Option<u64>, String> {
        if !self.shared.clock.is_virtual() {
            return Err("virtual time is only enabled in test mode".into());
        }
        let Some(deadline) = self.shared.earliest_deadline() else {
            return Ok(None);
        };
        let now = self.shared.clock.now();
        self.advance_time(deadline.saturating_duration_since(now))
            .map(Some)
    }

    /// Current logical clock reading in milliseconds since scheduler creation.
    pub fn virtual_now_ms(&self) -> Option<u64> {
        self.shared
            .clock
            .is_virtual()
            .then(|| self.shared.clock.elapsed_ms())
    }

    /// Returns a snapshot of the bounded deterministic trace if
    /// `SchedulerConfig::trace_capacity` was configured.
    pub fn trace_snapshot(&self) -> Option<DeterministicTrace> {
        self.shared.trace.as_ref().map(trace::TraceLog::snapshot)
    }

    /// Waits until all ready mailboxes, active handlers, and pending monitor
    /// deliveries are idle, while leaving future virtual-time timers and
    /// in-flight requests armed.
    pub fn wait_quiescent(&self, timeout: Duration) -> bool {
        let started = Instant::now();
        let deadline = started.checked_add(timeout);
        loop {
            let queues = &self.shared.run_queues;
            let before = (queues.total_completed(), queues.total_failed());
            let (pending_monitors, global_needed) = {
                let state = self.shared.lock();
                (state.monitors.pending_count(), state.global_signal_needed())
            };
            let active = self.shared.active_for_drain();
            let timer_due = queues.timer_due();
            if active == 0 && pending_monitors == 0 && !global_needed && !timer_due {
                let queued = self.queued_count();
                let active_after = self.shared.active_for_drain();
                let after = (queues.total_completed(), queues.total_failed());
                let global_after = self.shared.lock().global_signal_needed();
                if queued == 0
                    && active_after == 0
                    && before == after
                    && !global_after
                    && !queues.timer_due()
                {
                    return true;
                }
            }
            if deadline.is_none_or(|limit| Instant::now() >= limit) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}
