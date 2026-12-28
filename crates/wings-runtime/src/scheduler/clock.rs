use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const REAL_CLOCK: u64 = u64::MAX;
const MAX_VIRTUAL_NS: u64 = u64::MAX - 1;

/// Monotonic clock for a scheduler instance.
///
/// When `virtual_time` is disabled (default), reads delegate directly to
/// `Instant::now()` with a single atomic load. When enabled in test mode,
/// logical time starts at `epoch` (`0 ns`) and advances exclusively via
/// `advance()`.
pub(crate) struct SchedulerClock {
    epoch: Instant,
    virtual_ns: AtomicU64,
}

impl SchedulerClock {
    pub(crate) fn new(virtual_time: bool) -> Self {
        Self {
            epoch: Instant::now(),
            virtual_ns: AtomicU64::new(if virtual_time { 0 } else { REAL_CLOCK }),
        }
    }

    #[inline]
    pub(crate) fn epoch(&self) -> Instant {
        self.epoch
    }

    #[inline]
    pub(crate) fn is_virtual(&self) -> bool {
        self.virtual_ns.load(Ordering::Acquire) != REAL_CLOCK
    }

    #[inline]
    pub(crate) fn now(&self) -> Instant {
        let ns = self.virtual_ns.load(Ordering::Acquire);
        if ns == REAL_CLOCK {
            Instant::now()
        } else {
            self.epoch + Duration::from_nanos(ns)
        }
    }

    #[inline]
    pub(crate) fn elapsed_ns(&self) -> u64 {
        let ns = self.virtual_ns.load(Ordering::Acquire);
        if ns == REAL_CLOCK {
            self.epoch.elapsed().as_nanos().min(MAX_VIRTUAL_NS as u128) as u64
        } else {
            ns
        }
    }

    #[inline]
    pub(crate) fn elapsed_ns_at(&self, now: Instant) -> u64 {
        let ns = self.virtual_ns.load(Ordering::Acquire);
        if ns == REAL_CLOCK {
            now.saturating_duration_since(self.epoch)
                .as_nanos()
                .min(MAX_VIRTUAL_NS as u128) as u64
        } else {
            ns
        }
    }

    #[inline]
    pub(crate) fn elapsed_ms(&self) -> u64 {
        self.elapsed_ns() / 1_000_000
    }

    pub(crate) fn advance(&self, delta: Duration) -> Result<Instant, String> {
        let delta_ns = u64::try_from(delta.as_nanos())
            .map_err(|_| "virtual time delta overflow".to_string())?;
        let mut current = self.virtual_ns.load(Ordering::Acquire);
        loop {
            if current == REAL_CLOCK {
                return Err("virtual time is only enabled in test mode".into());
            }
            let next = current
                .checked_add(delta_ns)
                .filter(|&v| v <= MAX_VIRTUAL_NS)
                .ok_or_else(|| "virtual time overflow".to_string())?;
            match self.virtual_ns.compare_exchange_weak(
                current,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(self.epoch + Duration::from_nanos(next)),
                Err(actual) => current = actual,
            }
        }
    }
}
