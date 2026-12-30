use std::time::{Duration, Instant};

pub(super) const MIN_SPIN_WINDOW: Duration = Duration::from_micros(25);
pub(super) const INITIAL_SPIN_WINDOW: Duration = Duration::from_micros(60);
pub(super) const PEER_SPIN_WINDOW: Duration = Duration::from_micros(25);
pub(super) const MAX_SOLO_SPIN_WINDOW: Duration = Duration::from_micros(1500);
const SOLO_SPIN_GROW_STEP: Duration = Duration::from_micros(250);
const SOLO_SPIN_DECAY_IDLE: Duration = Duration::from_micros(3000);
/// If a short 8-step spin probe (~1-5 us on bare metal) stalls for >= 100 us of
/// wall-clock time, the thread was preempted by the OS or hypervisor; stop
/// busy-waiting immediately and decay the window so sibling threads and host
/// vCPUs are not starved.
pub(super) const SPIN_STALL_THRESHOLD: Duration = Duration::from_micros(100);
const LOW_QPS_MISS_DECAY_THRESHOLD: u8 = 2;

/// Adaptive BEAM-style worker idle spin controller with preemption-stall
/// detection and total-idle (`spun + parked`) convergence.
pub(super) struct AdaptiveSpin {
    min_spin: Duration,
    max_spin: Duration,
    window: Duration,
    missed_full_spins: u8,
}

impl AdaptiveSpin {
    pub(super) fn new(configured_max_spin: Duration) -> Self {
        let max_spin = configured_max_spin.min(MAX_SOLO_SPIN_WINDOW);
        let min_spin = MIN_SPIN_WINDOW.min(max_spin);
        let window = INITIAL_SPIN_WINDOW.min(max_spin);
        Self {
            min_spin,
            max_spin,
            window,
            missed_full_spins: 0,
        }
    }

    #[inline]
    pub(super) fn is_enabled(&self) -> bool {
        !self.window.is_zero()
    }

    /// Lower-index workers (`index < 4`) form the compact active prefix that
    /// absorbs bursts without park/unpark churn; higher-index overflow workers
    /// park immediately once their queue drains.
    #[inline]
    pub(super) fn window_for(&self, solo: bool, worker_index: usize) -> Duration {
        if solo {
            self.window
        } else if worker_index < 4 {
            PEER_SPIN_WINDOW.min(self.window)
        } else {
            Duration::ZERO
        }
    }

    /// Detects OS/hypervisor preemption stalls during a spin step. Returns
    /// `true` if a clock jump >= `SPIN_STALL_THRESHOLD` was observed, decaying
    /// the spin window so the caller can exit spinning and proceed to the
    /// Dekker pre-park queue recheck.
    #[inline]
    pub(super) fn observe_step(&mut self, prev: Instant, now: Instant) -> bool {
        self.observe_step_duration(now.saturating_duration_since(prev))
    }

    #[inline]
    fn observe_step_duration(&mut self, step_elapsed: Duration) -> bool {
        if step_elapsed >= SPIN_STALL_THRESHOLD {
            self.decay();
            true
        } else {
            false
        }
    }

    #[inline]
    pub(super) fn on_spin_hit(&mut self) {
        self.missed_full_spins = 0;
    }

    /// Updates `window` after waking from `park_timeout`, using `total_idle =
    /// spun + parked` so low-QPS intervals above `max_spin` (e.g. 2-3 ms) decay
    /// instead of pinning the worker at `max_spin`.
    pub(super) fn on_park_wake(&mut self, woke_for_work: bool, spun: Duration, parked: Duration) {
        let total_idle = spun.saturating_add(parked);
        if woke_for_work && total_idle < self.max_spin {
            self.missed_full_spins = 0;
            self.window = self
                .window
                .saturating_add(SOLO_SPIN_GROW_STEP)
                .min(self.max_spin);
        } else if !woke_for_work || total_idle >= SOLO_SPIN_DECAY_IDLE {
            self.decay();
        } else if spun >= self.min_spin {
            self.missed_full_spins = self.missed_full_spins.saturating_add(1);
            if self.missed_full_spins >= LOW_QPS_MISS_DECAY_THRESHOLD {
                self.decay();
            }
        }
    }

    #[inline]
    pub(super) fn on_idle_timeout(&mut self) {
        self.decay();
    }

    #[inline]
    fn decay(&mut self) {
        self.missed_full_spins = 0;
        self.window = (self.window / 2).max(self.min_spin);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_1000_rps_grows_spin_window_to_cover_arrival_gap() {
        let mut spin = AdaptiveSpin::new(Duration::from_micros(1500));
        assert_eq!(spin.window, INITIAL_SPIN_WINDOW);
        // Simulate 1000 RPS (1000 us inter-arrival gap): each miss parks for the
        // remainder of 1000 us, so `spun + parked == 1000 us < 1500 us`.
        for _ in 0..4 {
            let spun = spin.window;
            let parked = Duration::from_micros(1000).saturating_sub(spun);
            spin.on_park_wake(true, spun, parked);
        }
        assert_eq!(spin.window, Duration::from_micros(1060));
        assert!(spin.window > Duration::from_micros(1000));
    }

    #[test]
    fn preemption_stall_immediately_aborts_spin_and_decays_window() {
        let mut spin = AdaptiveSpin::new(Duration::from_micros(1500));
        spin.window = Duration::from_micros(1200);
        // Normal bare-metal probe (~2 us) never triggers stall detection.
        assert!(!spin.observe_step_duration(Duration::from_micros(2)));
        assert_eq!(spin.window, Duration::from_micros(1200));
        // Hypervisor / OS preemption jump (>= 100 us) aborts spin and halves window.
        assert!(spin.observe_step_duration(SPIN_STALL_THRESHOLD));
        assert_eq!(spin.window, Duration::from_micros(600));
        assert!(spin.observe_step_duration(Duration::from_micros(450)));
        assert_eq!(spin.window, Duration::from_micros(300));
    }

    #[test]
    fn low_qps_intervals_above_max_spin_decay_instead_of_pinning_at_max() {
        let mut spin = AdaptiveSpin::new(Duration::from_micros(1500));
        spin.window = Duration::from_micros(1500);
        // At ~400 RPS (2500 us gap), the worker exhausts 1500 us spinning and
        // parks for 1000 us (`parked < max_spin`, yet `spun + parked = 2500 us >= max_spin`).
        // Previously this kept the window pinned at 1500 us forever; now it decays.
        for _ in 0..16 {
            let spun = spin.window;
            let parked = Duration::from_micros(2500).saturating_sub(spun);
            spin.on_park_wake(true, spun, parked);
        }
        assert_eq!(spin.window, MIN_SPIN_WINDOW);
    }

    #[test]
    fn overflow_workers_and_zero_max_spin_do_not_spin() {
        let spin = AdaptiveSpin::new(Duration::from_micros(1500));
        assert_eq!(spin.window_for(true, 5), INITIAL_SPIN_WINDOW);
        assert_eq!(spin.window_for(false, 2), PEER_SPIN_WINDOW);
        assert_eq!(spin.window_for(false, 4), Duration::ZERO);

        let disabled = AdaptiveSpin::new(Duration::ZERO);
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.window_for(true, 0), Duration::ZERO);
    }
}
