use super::*;

pub(in crate::scheduler) const MAINTAIN_RETRY_BASE: Duration = Duration::from_millis(1);
const MAINTAIN_RETRY_MAX_SHIFT: u32 = 3; // 1ms -> 2ms -> 4ms -> 8ms

#[derive(Clone, Copy)]
pub(in crate::scheduler) struct MaintainOutcome {
    pub(in crate::scheduler) wake: WakeSignal,
    pub(in crate::scheduler) progressed: bool,
    pub(in crate::scheduler) blocked: bool,
}

impl MaintainOutcome {
    pub(in crate::scheduler) const EMPTY: Self = Self {
        wake: WakeSignal::NONE,
        progressed: false,
        blocked: false,
    };

    pub(in crate::scheduler) fn combine(self, other: Self) -> Self {
        Self {
            wake: self.wake.combine(other.wake),
            progressed: self.progressed || other.progressed,
            blocked: self.blocked || other.blocked,
        }
    }
}

impl RunQueues {
    #[inline]
    pub(in crate::scheduler) fn maintain_epoch(&self) -> u64 {
        self.maintain_epoch.load(Ordering::Acquire)
    }

    #[inline]
    pub(in crate::scheduler) fn maintain_retry_armed(&self) -> bool {
        self.maintain_retry_ns.load(Ordering::Relaxed) != u64::MAX
    }

    /// Signals that fresh global maintenance work or freed capacity arrived,
    /// cancelling any active backpressure backoff so workers retry promptly.
    #[inline]
    pub(in crate::scheduler) fn notify_maintain_work(&self) {
        self.maintain_epoch.fetch_add(1, Ordering::SeqCst);
        self.maintain_retry_step.store(0, Ordering::Relaxed);
        self.maintain_retry_ns.store(u64::MAX, Ordering::SeqCst);
    }

    #[inline]
    pub(in crate::scheduler) fn clear_maintain_retry(&self) {
        self.maintain_retry_step.store(0, Ordering::Relaxed);
        if self.maintain_retry_ns.load(Ordering::Relaxed) != u64::MAX {
            self.maintain_retry_ns.store(u64::MAX, Ordering::Release);
        }
    }

    /// Arms a bounded exponential backoff retry (`1ms..=8ms`) for global
    /// maintenance after a mailbox push was refused under byte-quota
    /// backpressure, unless a new maintenance event arrived since `epoch`.
    pub(in crate::scheduler) fn schedule_maintain_retry_if_unchanged(
        &self,
        epoch: u64,
        now: Instant,
        progressed: bool,
    ) {
        if progressed {
            self.maintain_retry_step.store(0, Ordering::Relaxed);
        } else if self.maintain_retry_waiting(now) {
            return;
        }
        let step = self
            .maintain_retry_step
            .fetch_add(1, Ordering::Relaxed)
            .min(MAINTAIN_RETRY_MAX_SHIFT);
        let backoff = MAINTAIN_RETRY_BASE * (1u32 << step);
        let deadline = self
            .clock
            .elapsed_ns_at(now)
            .saturating_add(backoff.as_nanos().min(u64::MAX as u128) as u64)
            .min(u64::MAX - 1);
        if self.maintain_epoch.load(Ordering::Acquire) != epoch {
            return;
        }
        self.maintain_retry_ns.store(deadline, Ordering::SeqCst);
        if self.maintain_epoch.load(Ordering::SeqCst) != epoch {
            self.maintain_retry_ns.store(u64::MAX, Ordering::SeqCst);
            return;
        }
        let _ = self.publish_earlier_timer(self.clock.epoch() + Duration::from_nanos(deadline));
    }

    pub(in crate::scheduler) fn maintain_retry_waiting(&self, now: Instant) -> bool {
        let retry = self.maintain_retry_ns.load(Ordering::SeqCst);
        retry != u64::MAX && self.clock.elapsed_ns_at(now) < retry
    }

    pub(in crate::scheduler) fn maintain_retry_deadline(&self) -> Option<Instant> {
        let retry = self.maintain_retry_ns.load(Ordering::Acquire);
        (retry != u64::MAX)
            .then(|| self.clock.epoch().checked_add(Duration::from_nanos(retry)))
            .flatten()
    }

    pub(in crate::scheduler) fn take_due_maintain_retry(&self, now: Instant) -> bool {
        let retry = self.maintain_retry_ns.load(Ordering::Acquire);
        if retry == u64::MAX || self.clock.elapsed_ns_at(now) < retry {
            return false;
        }
        self.maintain_retry_ns
            .compare_exchange(retry, u64::MAX, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }
}

impl Shared {
    #[inline]
    pub(in crate::scheduler) fn earliest_deadline(&self) -> Option<Instant> {
        [
            self.timers.next_deadline(),
            self.requests.next_deadline(),
            self.run_queues.maintain_retry_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    #[inline]
    pub(in crate::scheduler) fn publish_next_deadline(&self) {
        loop {
            let epoch = self.run_queues.timer_epoch();
            let deadline = self.earliest_deadline();
            if self.run_queues.publish_next_timer_checked(epoch, deadline) {
                break;
            }
        }
    }
}
