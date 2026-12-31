use std::ops::{Deref, DerefMut};
use std::sync::MutexGuard;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::{Shared, State};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedulerLockMetrics {
    pub acquisitions: u64,
    pub wait_ns: u64,
    pub held_ns: u64,
    pub max_wait_ns: u64,
    pub max_held_ns: u64,
    pub saturated: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedulerLockStatistics {
    pub worker_cpu: super::SchedulerWorkerCpu,
    pub claim: SchedulerLockMetrics,
    pub start: SchedulerLockMetrics,
    pub snapshot: SchedulerLockMetrics,
    pub finish: SchedulerLockMetrics,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedulerContentionMetrics {
    pub contended_acquisitions: u64,
    pub failed_attempts: u64,
    pub yield_calls: u64,
    pub wait_ns: u64,
    pub max_wait_ns: u64,
    pub saturated: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedulerContentionStatistics {
    pub fast_slot: SchedulerContentionMetrics,
    pub mailbox: SchedulerContentionMetrics,
}

#[derive(Clone, Copy)]
pub(super) enum LockPhase {
    Claim,
    Start,
    Snapshot,
    Finish,
}

#[derive(Default)]
struct Counters {
    acquisitions: AtomicU64,
    wait_ns: AtomicU64,
    held_ns: AtomicU64,
    max_wait_ns: AtomicU64,
    max_held_ns: AtomicU64,
    saturated: AtomicBool,
}

#[repr(align(64))]
#[derive(Default)]
pub(super) struct WorkerLockObservation {
    pub(super) cpu: super::cpu::WorkerCpuObservation,
    phases: [Counters; 4],
    sample_mask: AtomicU64,
    sample_seq: AtomicU64,
}

#[repr(align(64))]
#[derive(Default)]
pub(crate) struct ContentionCounters {
    acquisitions: AtomicU64,
    failures: AtomicU64,
    yields: AtomicU64,
    wait_ns: AtomicU64,
    max_wait_ns: AtomicU64,
    saturated: AtomicBool,
}

#[derive(Default)]
pub(super) struct LockContentionObservation {
    pub(super) fast_slot: ContentionCounters,
    pub(super) mailbox: ContentionCounters,
}

fn saturating_add_atomic(counter: &AtomicU64, saturated: &AtomicBool, value: u64) {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        let updated = current.saturating_add(value);
        match counter.compare_exchange_weak(current, updated, Ordering::Relaxed, Ordering::Relaxed)
        {
            Ok(_) => {
                if current.checked_add(value).is_none() {
                    saturated.store(true, Ordering::Relaxed);
                }
                return;
            }
            Err(actual) => current = actual,
        }
    }
}

impl ContentionCounters {
    pub(super) fn record_contended(&self, failures: u64, yields: u64, wait: Duration) {
        self.record(failures, yields, wait);
    }

    fn record(&self, failures: u64, yields: u64, wait: Duration) {
        let wait = u64::try_from(wait.as_nanos()).unwrap_or_else(|_| {
            self.saturated.store(true, Ordering::Relaxed);
            u64::MAX
        });
        saturating_add_atomic(&self.acquisitions, &self.saturated, 1);
        saturating_add_atomic(&self.failures, &self.saturated, failures);
        saturating_add_atomic(&self.yields, &self.saturated, yields);
        saturating_add_atomic(&self.wait_ns, &self.saturated, wait);
        self.max_wait_ns.fetch_max(wait, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> SchedulerContentionMetrics {
        SchedulerContentionMetrics {
            contended_acquisitions: self.acquisitions.load(Ordering::Relaxed),
            failed_attempts: self.failures.load(Ordering::Relaxed),
            yield_calls: self.yields.load(Ordering::Relaxed),
            wait_ns: self.wait_ns.load(Ordering::Relaxed),
            max_wait_ns: self.max_wait_ns.load(Ordering::Relaxed),
            saturated: self.saturated.load(Ordering::Relaxed),
        }
    }
}

impl LockContentionObservation {
    pub(super) fn snapshot(&self) -> SchedulerContentionStatistics {
        SchedulerContentionStatistics {
            fast_slot: self.fast_slot.snapshot(),
            mailbox: self.mailbox.snapshot(),
        }
    }
}

/// Exponential spin-then-yield backoff for short contended atomic waits.
pub(crate) struct Backoff {
    step: u32,
}

impl Backoff {
    const SPIN_LIMIT: u32 = 6;

    #[inline]
    pub(crate) const fn new() -> Self {
        Self { step: 0 }
    }

    /// Spins exponentially (`1, 2, 4, 8, 16, 32` hints) without yielding the OS thread.
    #[inline]
    pub(crate) fn spin(&mut self) {
        let shift = self.step.min(Self::SPIN_LIMIT - 1);
        for _ in 0..(1u32 << shift) {
            std::hint::spin_loop();
        }
        if self.step < Self::SPIN_LIMIT {
            self.step += 1;
        }
    }

    #[inline]
    pub(super) fn spin_for_tail(&mut self, tail: usize) -> bool {
        if !cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
            self.spin();
            return false;
        }
        // Start at 2^7 (~1 us) so brief multi-actor collisions resolve quickly without
        // stalling sibling queues, then escalate rapidly to 2^10..2^11 under sustained
        // single-mailbox contention to avoid Apple Silicon cache-line ping-pong.
        const INITIAL_SHIFT: u32 = 7;
        const MAX_SHIFT: u32 = 11;
        self.step = if self.step == 0 {
            INITIAL_SHIFT
        } else {
            (self.step + 3).min(MAX_SHIFT)
        };
        let spins = 1u32 << self.step;
        let jitter = (tail as u32).wrapping_mul(0x9e37_79b9) >> (u32::BITS + 2 - self.step);
        for _ in 0..(spins - jitter) {
            std::hint::spin_loop();
        }
        true
    }

    /// Spins exponentially (`1, 2, 4, 8, 16, 32` hints) before yielding the OS thread.
    /// Returns `true` if `thread::yield_now()` was invoked.
    #[inline]
    pub(crate) fn snooze(&mut self) -> bool {
        if self.step < Self::SPIN_LIMIT {
            self.spin();
            false
        } else {
            std::thread::yield_now();
            true
        }
    }
}

/// Compact 32-bit mutex with a single-CAS uncontended fast path and
/// OS-native blocking slow path (`__ulock_wait(UL_UNFAIR_LOCK)` on macOS,
/// `SYS_futex` on Linux, `yield_now()` fallback elsewhere / under Miri).
pub(crate) struct WordLock {
    state: AtomicU32,
}

impl WordLock {
    const UNLOCKED: u32 = 0;
    const LOCKED: u32 = 1;
    const WAITERS: u32 = 2;

    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU32::new(Self::UNLOCKED),
        }
    }

    #[inline]
    fn lock_token() -> u32 {
        platform_lock::current_lock_token()
    }

    #[inline]
    pub(crate) fn try_lock(&self) -> bool {
        self.state
            .compare_exchange(
                Self::UNLOCKED,
                Self::lock_token(),
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    #[inline]
    pub(crate) fn lock(&self) {
        if !self.try_lock() {
            self.lock_slow(None);
        }
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn lock_observed(&self, observation: Option<&ContentionCounters>) {
        if !self.try_lock() {
            self.lock_slow(observation);
        }
    }

    #[inline]
    pub(crate) fn unlock(&self) {
        let prev = self.state.swap(Self::UNLOCKED, Ordering::Release);
        if (prev & Self::WAITERS) != 0 {
            platform_lock::wake(&self.state);
        }
    }

    #[cold]
    #[inline(never)]
    fn lock_slow(&self, observation: Option<&ContentionCounters>) {
        let mut token = Self::lock_token();
        let mut backoff = Backoff::new();
        let mut failures = 1u64;
        let mut waits = 0u64;
        let contended_at = observation.map(|_| Instant::now());

        loop {
            let state = self.state.load(Ordering::Relaxed);
            if state == Self::UNLOCKED {
                if self
                    .state
                    .compare_exchange_weak(
                        Self::UNLOCKED,
                        token,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .is_ok()
                {
                    if let (Some(obs), Some(started)) = (observation, contended_at) {
                        obs.record(failures, waits, started.elapsed());
                    }
                    return;
                }
                failures = failures.saturating_add(1);
                continue;
            }

            if backoff.step < Backoff::SPIN_LIMIT {
                backoff.spin();
                continue;
            }

            let waited_state = state | Self::WAITERS;
            if (state & Self::WAITERS) == 0
                && self
                    .state
                    .compare_exchange_weak(
                        state,
                        waited_state,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_err()
            {
                continue;
            }

            platform_lock::wait(&self.state, waited_state);
            waits = waits.saturating_add(1);
            // Preserve the waiters bit when acquiring after a wake so other
            // sleeping waiters are still woken on unlock.
            token |= Self::WAITERS;
            backoff = Backoff::new();
        }
    }
}

#[cfg(all(target_os = "macos", not(miri)))]
mod platform_lock {
    use super::WordLock;
    use std::cell::Cell;
    use std::ffi::{c_int, c_void};
    use std::sync::atomic::AtomicU32;

    // XNU `UL_UNFAIR_LOCK`: encodes the holder's Mach port above bits 0..2
    // so blocked waiters donate priority to the holder.
    const UL_UNFAIR_LOCK: u32 = 2;

    unsafe extern "C" {
        fn __ulock_wait(operation: u32, addr: *mut c_void, value: u64, timeout: u32) -> c_int;
        fn __ulock_wake(operation: u32, addr: *mut c_void, wake_value: u64) -> c_int;
    }

    thread_local! {
        static MACH_LOCK_TOKEN: Cell<u32> = const { Cell::new(0) };
    }

    #[inline]
    pub(super) fn current_lock_token() -> u32 {
        MACH_LOCK_TOKEN.with(|cell| {
            let cached = cell.get();
            if cached != 0 {
                cached
            } else {
                // SAFETY: `pthread_self()` returns the calling thread handle for `pthread_mach_thread_np`.
                let port = unsafe { libc::pthread_mach_thread_np(libc::pthread_self()) };
                let token = (port & !WordLock::WAITERS) | WordLock::LOCKED;
                cell.set(token);
                token
            }
        })
    }

    #[inline]
    pub(super) fn wait(word: &AtomicU32, expected: u32) {
        // SAFETY: `__error()` returns this thread's `errno`; `word.as_ptr()` is a live aligned `AtomicU32`.
        unsafe {
            let errno_ptr = libc::__error();
            let saved = *errno_ptr;
            let _ = __ulock_wait(
                UL_UNFAIR_LOCK,
                word.as_ptr().cast::<c_void>(),
                u64::from(expected),
                0,
            );
            *errno_ptr = saved;
        }
    }

    #[inline]
    pub(super) fn wake(word: &AtomicU32) {
        // SAFETY: `__error()` returns this thread's `errno`; `word.as_ptr()` is a live aligned `AtomicU32`.
        unsafe {
            let errno_ptr = libc::__error();
            let saved = *errno_ptr;
            let _ = __ulock_wake(UL_UNFAIR_LOCK, word.as_ptr().cast::<c_void>(), 0);
            *errno_ptr = saved;
        }
    }
}

#[cfg(all(target_os = "linux", not(miri)))]
mod platform_lock {
    use super::WordLock;
    use std::sync::atomic::AtomicU32;

    #[inline]
    pub(super) fn current_lock_token() -> u32 {
        WordLock::LOCKED
    }

    #[inline]
    pub(super) fn wait(word: &AtomicU32, expected: u32) {
        // SAFETY: `__errno_location()` returns this thread's `errno`; `word.as_ptr()` is a live aligned futex word.
        unsafe {
            let errno_ptr = libc::__errno_location();
            let saved = *errno_ptr;
            let _ = libc::syscall(
                libc::SYS_futex,
                word.as_ptr(),
                libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG,
                expected,
                std::ptr::null::<libc::timespec>(),
            );
            *errno_ptr = saved;
        }
    }

    #[inline]
    pub(super) fn wake(word: &AtomicU32) {
        // SAFETY: `__errno_location()` returns this thread's `errno`; `word.as_ptr()` is a live aligned futex word.
        unsafe {
            let errno_ptr = libc::__errno_location();
            let saved = *errno_ptr;
            let _ = libc::syscall(
                libc::SYS_futex,
                word.as_ptr(),
                libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG,
                1i32,
            );
            *errno_ptr = saved;
        }
    }
}

#[cfg(any(not(any(target_os = "macos", target_os = "linux")), miri))]
mod platform_lock {
    use super::WordLock;
    use std::sync::atomic::AtomicU32;

    #[inline]
    pub(super) fn current_lock_token() -> u32 {
        WordLock::LOCKED
    }

    #[inline]
    pub(super) fn wait(_word: &AtomicU32, _expected: u32) {
        std::thread::yield_now();
    }

    #[inline]
    pub(super) fn wake(_word: &AtomicU32) {}
}

impl Counters {
    fn nanos(&self, duration: Duration) -> u64 {
        u64::try_from(duration.as_nanos()).unwrap_or_else(|_| {
            self.saturated.store(true, Ordering::Relaxed);
            u64::MAX
        })
    }

    fn record(&self, wait: Duration, held: Duration) {
        let wait = self.nanos(wait);
        let held = self.nanos(held);
        saturating_add_atomic(&self.acquisitions, &self.saturated, 1);
        saturating_add_atomic(&self.wait_ns, &self.saturated, wait);
        saturating_add_atomic(&self.held_ns, &self.saturated, held);
        self.max_wait_ns.fetch_max(wait, Ordering::Relaxed);
        self.max_held_ns.fetch_max(held, Ordering::Relaxed);
    }

    fn record_unsampled(&self) {
        saturating_add_atomic(&self.acquisitions, &self.saturated, 1);
    }

    fn snapshot(&self) -> SchedulerLockMetrics {
        SchedulerLockMetrics {
            acquisitions: self.acquisitions.load(Ordering::Relaxed),
            wait_ns: self.wait_ns.load(Ordering::Relaxed),
            held_ns: self.held_ns.load(Ordering::Relaxed),
            max_wait_ns: self.max_wait_ns.load(Ordering::Relaxed),
            max_held_ns: self.max_held_ns.load(Ordering::Relaxed),
            saturated: self.saturated.load(Ordering::Relaxed),
        }
    }
}

impl WorkerLockObservation {
    /// Sets the timing sample stride (rounded up to a power of two; `1` = sample every lock).
    /// Non-sampled acquisitions still increment `acquisitions` without calling `Instant::now()`.
    pub(super) fn set_sample_stride(&self, stride: u64) {
        let mask = stride.max(1).next_power_of_two().saturating_sub(1);
        self.sample_mask.store(mask, Ordering::Relaxed);
    }

    #[inline]
    fn should_sample_timing(&self) -> bool {
        let mask = self.sample_mask.load(Ordering::Relaxed);
        if mask == 0 {
            return true;
        }
        (self.sample_seq.fetch_add(1, Ordering::Relaxed) & mask) == 0
    }

    pub(super) fn snapshot(&self) -> SchedulerLockStatistics {
        SchedulerLockStatistics {
            worker_cpu: self.cpu.snapshot(),
            claim: self.phases[LockPhase::Claim as usize].snapshot(),
            start: self.phases[LockPhase::Start as usize].snapshot(),
            snapshot: self.phases[LockPhase::Snapshot as usize].snapshot(),
            finish: self.phases[LockPhase::Finish as usize].snapshot(),
        }
    }
}

struct Measurement<'observer> {
    counters: &'observer Counters,
    wait: Duration,
    acquired: Instant,
}

pub(super) struct WorkerStateGuard<'state> {
    shared: &'state Shared,
    state: Option<MutexGuard<'state, State>>,
    measurement: Option<Measurement<'state>>,
}

impl Shared {
    pub(super) fn worker_lock(&self, worker: usize, phase: LockPhase) -> WorkerStateGuard<'_> {
        match self.lock_observations.get(worker) {
            Some(observer) => {
                let counters = &observer.phases[phase as usize];
                if observer.should_sample_timing() {
                    let requested = Instant::now();
                    let state = self.lock();
                    let acquired = Instant::now();
                    WorkerStateGuard {
                        shared: self,
                        state: Some(state),
                        measurement: Some(Measurement {
                            counters,
                            wait: acquired.duration_since(requested),
                            acquired,
                        }),
                    }
                } else {
                    counters.record_unsampled();
                    WorkerStateGuard {
                        shared: self,
                        state: Some(self.lock()),
                        measurement: None,
                    }
                }
            }
            None => WorkerStateGuard {
                shared: self,
                state: Some(self.lock()),
                measurement: None,
            },
        }
    }
}

impl Deref for WorkerStateGuard<'_> {
    type Target = State;

    fn deref(&self) -> &State {
        self.state.as_deref().expect("held worker state")
    }
}

impl DerefMut for WorkerStateGuard<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.state.as_deref_mut().expect("held worker state")
    }
}

impl Drop for WorkerStateGuard<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.state.as_deref_mut() {
            self.shared.publish_signal(state);
        }
        let measured = self.measurement.as_ref().map(|measurement| {
            (
                measurement.counters,
                measurement.wait,
                measurement.acquired.elapsed(),
            )
        });
        drop(self.state.take());
        if let Some((counters, wait, held)) = measured {
            counters.record(wait, held);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ResourceAccount, Resources, Scheduler, SchedulerConfig};

    fn limits() -> Resources {
        Resources {
            bytes: 128 << 20,
            processes: 4,
            messages: 8,
            requests: 8,
        }
    }

    fn fixture(enabled: bool) -> (ResourceAccount, ResourceAccount, Scheduler) {
        let runtime = ResourceAccount::runtime(limits());
        let tenant = runtime.tenant_accounted(limits()).unwrap();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 1,
                requests: 1,
                lock_statistics: enabled,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        (runtime, tenant, scheduler)
    }

    #[test]
    fn lock_counters_preserve_totals_maxima_and_phase_separation() {
        let observer = WorkerLockObservation::default();
        let counters = &observer.phases[LockPhase::Start as usize];
        counters.record(Duration::from_nanos(7), Duration::from_nanos(11));
        counters.record(Duration::from_nanos(3), Duration::from_nanos(19));
        assert_eq!(
            observer.snapshot(),
            SchedulerLockStatistics {
                start: SchedulerLockMetrics {
                    acquisitions: 2,
                    wait_ns: 10,
                    held_ns: 30,
                    max_wait_ns: 7,
                    max_held_ns: 19,
                    saturated: false,
                },
                ..SchedulerLockStatistics::default()
            }
        );
    }

    #[test]
    fn lock_counters_saturate_without_wrapping_or_hiding_duration_overflow() {
        let counters = Counters::default();
        counters.acquisitions.store(u64::MAX, Ordering::Relaxed);
        counters.wait_ns.store(u64::MAX - 1, Ordering::Relaxed);
        counters.record(Duration::from_nanos(7), Duration::MAX);
        let snapshot = counters.snapshot();
        assert_eq!(snapshot.acquisitions, u64::MAX);
        assert_eq!(snapshot.wait_ns, u64::MAX);
        assert_eq!(snapshot.held_ns, u64::MAX);
        assert_eq!(snapshot.max_held_ns, u64::MAX);
        assert!(snapshot.saturated);
        counters.record(Duration::from_nanos(1), Duration::from_nanos(1));
        assert_eq!(counters.snapshot().held_ns, u64::MAX);
    }

    #[test]
    fn contention_counters_track_failures_yields_wait_and_saturation() {
        let counters = ContentionCounters::default();
        counters.record(3, 1, Duration::from_nanos(7));
        counters.record(5, 2, Duration::from_nanos(11));
        assert_eq!(
            counters.snapshot(),
            SchedulerContentionMetrics {
                contended_acquisitions: 2,
                failed_attempts: 8,
                yield_calls: 3,
                wait_ns: 18,
                max_wait_ns: 11,
                saturated: false,
            }
        );
        counters.failures.store(u64::MAX, Ordering::Relaxed);
        counters.record(1, 0, Duration::ZERO);
        assert!(counters.snapshot().saturated);
    }

    #[test]
    fn uncontended_word_lock_does_not_report_contention() {
        let lock = WordLock::new();
        let counters = ContentionCounters::default();
        lock.lock_observed(Some(&counters));
        lock.unlock();
        assert_eq!(counters.snapshot(), SchedulerContentionMetrics::default());
    }

    #[test]
    fn word_lock_records_a_waiter_after_the_lock_is_released() {
        let lock = WordLock::new();
        let counters = ContentionCounters::default();
        lock.lock();
        let (started, receiver) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                started.send(()).unwrap();
                lock.lock_observed(Some(&counters));
                lock.unlock();
            });
            receiver.recv_timeout(Duration::from_secs(1)).unwrap();
            // Wait deterministically until the contender finishes spinning and sets `WAITERS`,
            // avoiding wall-clock sleep races (especially under Miri's cooperative scheduler).
            while (lock.state.load(Ordering::Acquire) & WordLock::WAITERS) == 0 {
                std::thread::yield_now();
            }
            lock.unlock();
            worker.join().unwrap();
        });
        let statistics = counters.snapshot();
        assert_eq!(statistics.contended_acquisitions, 1);
        assert!(statistics.failed_attempts > 0);
        assert!(statistics.yield_calls > 0);
        assert!(statistics.max_wait_ns <= statistics.wait_ns);
        assert!(!statistics.saturated);
    }

    #[test]
    fn word_lock_preserves_mutual_exclusion_under_multi_thread_contention() {
        use std::cell::UnsafeCell;
        struct SharedCounter {
            lock: WordLock,
            value: UnsafeCell<u64>,
        }
        // SAFETY: `value` is only accessed while `lock` is held or after all scoped threads join.
        unsafe impl Sync for SharedCounter {}

        let shared = SharedCounter {
            lock: WordLock::new(),
            value: UnsafeCell::new(0),
        };
        let threads = if cfg!(miri) { 2 } else { 6 };
        let iters = if cfg!(miri) { 50 } else { 20_000 };
        std::thread::scope(|scope| {
            for _ in 0..threads {
                let shared = &shared;
                scope.spawn(move || {
                    for _ in 0..iters {
                        shared.lock.lock();
                        // SAFETY: `shared.lock` provides exclusive access to `shared.value`.
                        unsafe { *shared.value.get() += 1 };
                        shared.lock.unlock();
                    }
                });
            }
        });
        // SAFETY: All scoped worker threads have joined so this thread has exclusive access.
        assert_eq!(unsafe { *shared.value.get() }, (threads * iters) as u64);
    }

    #[test]
    fn lock_statistics_concurrent_queries_do_not_lose_records() {
        let counters = Counters::default();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let counters = &counters;
                scope.spawn(move || {
                    for _ in 0..1000 {
                        counters.record(Duration::from_nanos(2), Duration::from_nanos(3));
                        let _ = counters.snapshot();
                    }
                });
            }
        });
        assert_eq!(
            counters.snapshot(),
            SchedulerLockMetrics {
                acquisitions: 4000,
                wait_ns: 8000,
                held_ns: 12000,
                max_wait_ns: 2,
                max_held_ns: 3,
                saturated: false,
            }
        );
    }

    #[test]
    fn worker_lock_guard_is_optional_and_records_each_phase_on_release() {
        for enabled in [false, true] {
            let (runtime, tenant, scheduler) = fixture(enabled);
            let handle = scheduler.handle();
            assert!(handle.lock_statistics(2).is_err());
            assert_eq!(handle.lock_statistics(0).unwrap().is_some(), enabled);
            assert_eq!(handle.contention_statistics().is_some(), enabled);
            if let Some(statistics) = handle.lock_statistics(0).unwrap() {
                assert_eq!(
                    statistics.worker_cpu,
                    super::super::SchedulerWorkerCpu::Pending
                );
            }
            drop(scheduler);
            for worker in 0..2 {
                if let Some(statistics) = handle.lock_statistics(worker).unwrap() {
                    assert!(matches!(
                        statistics.worker_cpu,
                        super::super::SchedulerWorkerCpu::Nanoseconds(_)
                    ));
                }
            }
            for (worker, phase) in [
                (0, LockPhase::Start),
                (1, LockPhase::Snapshot),
                (0, LockPhase::Finish),
            ] {
                let before = handle.lock_statistics(worker).unwrap();
                let guard = handle.shared.worker_lock(worker, phase);
                assert!(guard.closed);
                assert!(handle.shared.state.try_lock().is_err());
                assert_eq!(handle.lock_statistics(worker).unwrap(), before);
                drop(guard);
                assert!(handle.shared.state.try_lock().is_ok());
                let after = handle.lock_statistics(worker).unwrap();
                if enabled {
                    let metric = match phase {
                        LockPhase::Start => after.unwrap().start,
                        LockPhase::Snapshot => after.unwrap().snapshot,
                        LockPhase::Finish => after.unwrap().finish,
                        LockPhase::Claim => unreachable!(),
                    };
                    assert_eq!(metric.acquisitions, 1);
                    assert!(metric.wait_ns >= metric.max_wait_ns);
                    assert!(metric.held_ns >= metric.max_held_ns);
                    assert!(!metric.saturated);
                } else {
                    assert_eq!(after, None);
                }
            }
            drop((handle, tenant));
            assert_eq!(runtime.used(), Resources::default());
        }
    }

    #[test]
    fn worker_lock_contention_preserves_the_original_mutex_and_final_counts() {
        let (runtime, tenant, scheduler) = fixture(true);
        let handle = scheduler.handle();
        drop(scheduler);
        let guard = handle.shared.lock();
        let (attempted, receiver) = std::sync::mpsc::sync_channel(0);
        std::thread::scope(|scope| {
            let shared = &handle.shared;
            let worker = scope.spawn(move || {
                attempted.send(()).unwrap();
                let state = shared.worker_lock(0, LockPhase::Finish);
                assert!(state.closed);
            });
            receiver.recv_timeout(Duration::from_secs(3)).unwrap();
            assert_eq!(
                handle
                    .lock_statistics(0)
                    .unwrap()
                    .unwrap()
                    .finish
                    .acquisitions,
                0
            );
            drop(guard);
            worker.join().unwrap();
        });
        assert_eq!(
            handle
                .lock_statistics(0)
                .unwrap()
                .unwrap()
                .finish
                .acquisitions,
            1
        );
        drop((handle, tenant));
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn lock_observation_storage_is_admitted_and_retained_until_the_last_handle() {
        let (runtime, tenant, scheduler) = fixture(false);
        let unobserved = scheduler.handle.shared._charge.amount().bytes;
        drop((scheduler, tenant));
        assert_eq!(runtime.used(), Resources::default());
        let tenant = runtime.tenant_accounted(limits()).unwrap();
        let baseline = runtime.used();
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: 1,
                requests: 1,
                lock_statistics: true,
                ..SchedulerConfig::default()
            },
        )
        .unwrap();
        let observed = scheduler.handle.shared._charge.amount().bytes;
        assert_eq!(
            observed - unobserved,
            (2 * std::mem::size_of::<WorkerLockObservation>()
                + std::mem::size_of::<LockContentionObservation>()
                + 2 * std::mem::size_of::<usize>()) as u64
        );
        let handle = scheduler.handle();
        drop(scheduler);
        assert!(runtime.used().bytes > baseline.bytes);
        assert!(handle.lock_statistics(0).unwrap().is_some());
        let last = handle.clone();
        drop(handle);
        assert!(last.lock_statistics(1).unwrap().is_some());
        drop(last);
        assert_eq!(runtime.used(), baseline);
        for restrict_runtime in [false, true] {
            let account = if restrict_runtime { &runtime } else { &tenant };
            let fill = account
                .reserve(Resources {
                    bytes: account.limit().bytes - account.used().bytes - observed + 1,
                    ..Resources::default()
                })
                .unwrap();
            let filled = runtime.used();
            assert!(
                Scheduler::new(
                    &tenant,
                    SchedulerConfig {
                        workers: 2,
                        capacity: 1,
                        requests: 1,
                        lock_statistics: true,
                        ..SchedulerConfig::default()
                    }
                )
                .is_err()
            );
            assert_eq!(runtime.used(), filled);
            drop(fill);
            assert_eq!(runtime.used(), baseline);
        }
        drop(tenant);
        assert_eq!(runtime.used(), Resources::default());
    }

    #[test]
    fn lock_observation_sampling_preserves_acquisition_counts() {
        let observer = WorkerLockObservation::default();
        observer.set_sample_stride(8);
        let mut sampled = 0u64;
        for _ in 0..64 {
            if observer.should_sample_timing() {
                sampled += 1;
                observer.phases[LockPhase::Claim as usize]
                    .record(Duration::from_nanos(10), Duration::from_nanos(20));
            } else {
                observer.phases[LockPhase::Claim as usize].record_unsampled();
            }
        }
        assert_eq!(sampled, 8);
        let stats = observer.snapshot().claim;
        assert_eq!(stats.acquisitions, 64);
        assert_eq!(stats.wait_ns, 80);
        assert_eq!(stats.held_ns, 160);
    }

    #[test]
    fn spin_for_tail_escalates_cleanly() {
        let mut backoff = Backoff::new();
        let refreshed = backoff.spin_for_tail(1);
        if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
            assert!(refreshed);
            assert_eq!(backoff.step, 7);
            assert!(backoff.spin_for_tail(2));
            assert_eq!(backoff.step, 10);
            assert!(backoff.spin_for_tail(3));
            assert_eq!(backoff.step, 11);
            assert!(backoff.spin_for_tail(4));
            assert_eq!(backoff.step, 11);
        } else {
            assert!(!refreshed);
            assert_eq!(backoff.step, 1);
            for _ in 0..8 {
                assert!(!backoff.spin_for_tail(2));
            }
            assert_eq!(backoff.step, Backoff::SPIN_LIMIT);
        }
    }
}
