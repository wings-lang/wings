//! Fixed-memory latency histograms for the scheduler.
//!
//! Each [`Histogram`] counts durations into power-of-two buckets (the first
//! bucket holds everything up to 256 ns, the last finite one reaches about
//! 17 s, the final bucket is unbounded). Recording is one relaxed atomic add on
//! a thread-sharded line plus one for the running sum, so it stays off shared
//! cache lines; reading sums the shards.
//!
//! Callers decide how often to record. Hot paths (execution slices, schedule
//! delay) sample one event in N without thread-local state, which is costly on
//! some platforms; rare ones (asks, GC) record every event.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// Finite upper bounds are `FIRST_BOUND_NS << index`; the last bucket is `+Inf`.
pub const BUCKETS: usize = 28;
const FIRST_BOUND_NS: u64 = 256;
const SHARDS: usize = 8;

#[repr(align(64))]
struct Shard {
    buckets: [AtomicU64; BUCKETS],
    sum_ns: AtomicU64,
    max_ns: AtomicU64,
}

pub struct Histogram {
    shards: [Shard; SHARDS],
}

static NEXT_SHARD: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static SHARD_INDEX: usize = NEXT_SHARD.fetch_add(1, Ordering::Relaxed) % SHARDS;
}

/// Upper bound in nanoseconds of bucket `index`, `None` for the last bucket.
pub fn bucket_bound_ns(index: usize) -> Option<u64> {
    (index < BUCKETS - 1).then(|| FIRST_BOUND_NS << index)
}

fn bucket_index(nanos: u64) -> usize {
    if nanos <= FIRST_BOUND_NS {
        return 0;
    }
    (((nanos - 1) / FIRST_BOUND_NS).ilog2() as usize + 1).min(BUCKETS - 1)
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| Shard {
                buckets: std::array::from_fn(|_| AtomicU64::new(0)),
                sum_ns: AtomicU64::new(0),
                max_ns: AtomicU64::new(0),
            }),
        }
    }
}

impl Histogram {
    #[inline]
    pub fn record(&self, duration: Duration) {
        self.record_ns(u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX));
    }

    #[inline]
    pub fn record_ns(&self, nanos: u64) {
        let shard = &self.shards[SHARD_INDEX.try_with(|&index| index).unwrap_or(0)];
        shard.buckets[bucket_index(nanos)].fetch_add(1, Ordering::Relaxed);
        shard.sum_ns.fetch_add(nanos, Ordering::Relaxed);
        // Plain load first: the maximum rarely changes, so this stays a read.
        if nanos > shard.max_ns.load(Ordering::Relaxed) {
            shard.max_ns.fetch_max(nanos, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> HistogramSnapshot {
        let mut buckets = vec![0u64; BUCKETS];
        let mut sum_ns = 0u64;
        let mut max_ns = 0u64;
        for shard in &self.shards {
            for (total, bucket) in buckets.iter_mut().zip(&shard.buckets) {
                *total += bucket.load(Ordering::Relaxed);
            }
            sum_ns = sum_ns.saturating_add(shard.sum_ns.load(Ordering::Relaxed));
            max_ns = max_ns.max(shard.max_ns.load(Ordering::Relaxed));
        }
        let count = buckets.iter().sum();
        HistogramSnapshot {
            buckets,
            count,
            sum_ns,
            max_ns,
        }
    }
}

/// Point-in-time copy of a latency `Histogram`. `buckets` are per-bucket counts, not
/// cumulative.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistogramSnapshot {
    pub buckets: Vec<u64>,
    pub count: u64,
    pub sum_ns: u64,
    /// The largest single value recorded (exact, not a bucket bound).
    pub max_ns: u64,
}

impl HistogramSnapshot {
    /// Upper bound, in nanoseconds, of the bucket holding the `q` quantile
    /// (`0.0..=1.0`); `None` when empty or when it falls in the unbounded
    /// bucket. Buckets are a factor of two apart, so this overestimates by up
    /// to 2x.
    pub fn quantile_upper_ns(&self, q: f64) -> Option<u64> {
        if self.count == 0 {
            return None;
        }
        let target = ((self.count as f64) * q.clamp(0.0, 1.0)).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (index, count) in self.buckets.iter().enumerate() {
            seen += count;
            if seen >= target {
                return bucket_bound_ns(index);
            }
        }
        None
    }
}

/// Nanoseconds on a process-wide monotonic clock, for timestamps that are
/// stored in atomics and compared on other threads.
pub fn monotonic_ns() -> u64 {
    static EPOCH: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let nanos = EPOCH.get_or_init(Instant::now).elapsed().as_nanos();
    // Never zero, so zero can mean "unset" in an atomic.
    u64::try_from(nanos).unwrap_or(u64::MAX).max(1)
}

/// Microseconds on the monotonic clock, truncated to 32 bits (wraps after
/// about 71 minutes) and never zero. Only differences between two readings
/// taken less than that apart mean anything.
pub fn monotonic_us32() -> u32 {
    (monotonic_ns() / 1000) as u32 | 1
}

/// One in this many execution slices is timed (a power of two).
pub const SLICE_SAMPLE_EVERY: u32 = 64;
/// A push at a queue position that is a multiple of this (a power of two)
/// timestamps its idle-to-runnable transition.
pub const SCHEDULE_SAMPLE_EVERY: usize = 16;

#[derive(Default)]
pub(crate) struct SliceSampler(u32);

impl SliceSampler {
    #[inline]
    pub(crate) fn sample(&mut self) -> bool {
        self.0 = self.0.wrapping_add(1);
        self.0 & (SLICE_SAMPLE_EVERY - 1) == 0
    }
}

/// The scheduler's sampled latency histograms.
#[derive(Default)]
pub struct SchedulerLatency {
    /// A worker running one actor's handler: one fast-path message, or one
    /// preemption slice of a longer handler.
    pub execution_slice: Histogram,
    /// An actor going from idle to runnable until a worker claims it.
    pub schedule_delay: Histogram,
    /// Garbage-collection pauses executed by actors owned by this scheduler.
    pub gc_pause: Histogram,
}

/// Process-wide fallback GC pause histogram for standalone `ScalarProcess`
/// collections executed outside a `Scheduler`.
pub static GC_PAUSE: std::sync::LazyLock<Histogram> = std::sync::LazyLock::new(Histogram::default);

thread_local! {
    static GC_PAUSE_SINK: std::cell::Cell<*const Histogram> =
        const { std::cell::Cell::new(std::ptr::null()) };
}

pub(crate) struct GcPauseScope {
    previous: *const Histogram,
}

impl GcPauseScope {
    /// Routes `record_gc_pause` calls on the current thread to `sink` until
    /// this guard drops.
    ///
    /// # Safety
    /// `sink` must remain valid and immobile until this guard is dropped.
    #[inline]
    pub(crate) unsafe fn enter(sink: &Histogram) -> Self {
        let previous = GC_PAUSE_SINK.replace(std::ptr::from_ref(sink));
        Self { previous }
    }
}

impl Drop for GcPauseScope {
    #[inline]
    fn drop(&mut self) {
        GC_PAUSE_SINK.set(self.previous);
    }
}

/// Records one GC pause into the active scheduler's latency histogram when
/// executing inside a `GcPauseScope`, or into the process-wide `GC_PAUSE`
/// fallback for standalone `ScalarProcess` executions.
#[inline]
pub(crate) fn record_gc_pause(duration: Duration) {
    let sink = GC_PAUSE_SINK.get();
    if !sink.is_null() {
        // SAFETY: `GcPauseScope::enter` guarantees `sink` outlives this scope.
        unsafe { (&*sink).record(duration) };
    } else {
        GC_PAUSE.record(duration);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bucket_bounds_double_and_values_land_on_the_right_side() {
        assert_eq!(bucket_bound_ns(0), Some(256));
        assert_eq!(bucket_bound_ns(1), Some(512));
        assert_eq!(bucket_bound_ns(BUCKETS - 2), Some(256 << (BUCKETS - 2)));
        assert_eq!(bucket_bound_ns(BUCKETS - 1), None);
        for (nanos, expected) in [
            (0, 0),
            (256, 0),
            (257, 1),
            (512, 1),
            (513, 2),
            (1024, 2),
            (1025, 3),
            (u64::MAX, BUCKETS - 1),
        ] {
            assert_eq!(bucket_index(nanos), expected, "{nanos} ns");
        }
        // A value on a bound belongs to that bucket: bounds are inclusive.
        for index in 0..BUCKETS - 1 {
            let bound = bucket_bound_ns(index).unwrap();
            assert_eq!(bucket_index(bound), index);
            assert_eq!(bucket_index(bound + 1), index + 1);
        }
    }

    #[test]
    fn snapshot_sums_threads_and_reports_quantiles() {
        let histogram = Histogram::default();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..990 {
                        histogram.record_ns(300);
                    }
                    for _ in 0..10 {
                        histogram.record_ns(100_000);
                    }
                });
            }
        });
        let snapshot = histogram.snapshot();
        assert_eq!(snapshot.count, 4000);
        assert_eq!(snapshot.sum_ns, 4 * (990 * 300 + 10 * 100_000));
        assert_eq!(snapshot.max_ns, 100_000);
        assert_eq!(snapshot.quantile_upper_ns(0.5), Some(512));
        assert_eq!(snapshot.quantile_upper_ns(0.99), Some(512));
        assert_eq!(snapshot.quantile_upper_ns(0.999), Some(131_072));
        assert_eq!(HistogramSnapshot::default().quantile_upper_ns(0.5), None);
    }

    #[test]
    fn snapshot_keeps_individual_counts_including_the_unbounded_bucket() {
        let histogram = Histogram::default();
        histogram.record_ns(100);
        histogram.record_ns(600);
        histogram.record_ns(u64::MAX);
        let snapshot = histogram.snapshot();
        assert_eq!(snapshot.buckets.len(), BUCKETS);
        assert_eq!(&snapshot.buckets[..3], &[1, 0, 1]);
        assert_eq!(snapshot.buckets[BUCKETS - 1], 1);
        assert_eq!(snapshot.count, 3);
        assert_eq!(snapshot.max_ns, u64::MAX);
        assert_eq!(snapshot.quantile_upper_ns(1.0), None);
    }

    #[test]
    fn slice_sampling_is_one_in_n_per_worker() {
        for mut sampler in [SliceSampler::default(), SliceSampler(u32::MAX - 15)] {
            let hits = (0..1024).filter(|_| sampler.sample()).count();
            assert_eq!(hits, 1024 / SLICE_SAMPLE_EVERY as usize);
        }
    }

    #[test]
    fn microsecond_clock_is_never_zero_and_differences_survive_wrapping() {
        assert_ne!(monotonic_us32(), 0);
        assert_eq!(5u32.wrapping_sub(u32::MAX - 4), 10);
    }

    #[test]
    fn monotonic_clock_is_never_zero_and_does_not_go_back() {
        let first = monotonic_ns();
        assert!(first >= 1);
        assert!(monotonic_ns() >= first);
    }
}
