use super::*;

impl SharedMailbox {
    pub(super) const TIMER_FLAG_BIT: u8 = 0x80;
    pub(super) const QUEUED_WORKER_MASK: u8 = 0x7F;
    pub(super) const QUEUED_WORKER_NONE: u8 = 0x7F;

    #[inline]
    pub(in crate::scheduler) fn mark_has_scheduled_timer(&self) {
        self.inner
            .timer_and_queued_worker
            .fetch_or(Self::TIMER_FLAG_BIT, Ordering::Release);
    }

    #[inline]
    pub(in crate::scheduler) fn has_scheduled_timer(&self) -> bool {
        (self.inner.timer_and_queued_worker.load(Ordering::Acquire) & Self::TIMER_FLAG_BIT) != 0
    }

    #[inline]
    pub(in crate::scheduler) fn set_queued_worker(&self, worker: usize) {
        let encoded = (worker as u8) & Self::QUEUED_WORKER_MASK;
        let mut cur = self.inner.timer_and_queued_worker.load(Ordering::Relaxed);
        loop {
            let next = (cur & Self::TIMER_FLAG_BIT) | encoded;
            if next == cur {
                return;
            }
            match self.inner.timer_and_queued_worker.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    #[inline]
    pub(in crate::scheduler) fn queued_worker_hint(&self) -> Option<usize> {
        let w =
            self.inner.timer_and_queued_worker.load(Ordering::Relaxed) & Self::QUEUED_WORKER_MASK;
        (w != Self::QUEUED_WORKER_NONE).then_some(usize::from(w))
    }
}
