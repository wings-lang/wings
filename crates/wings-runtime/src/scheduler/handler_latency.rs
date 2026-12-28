//! Sampled execution time per actor handler.
//!
//! The execution-slice histogram says how long handlers run overall; this says
//! which handler is the slow one. It is fed only by the sampled slices (one in
//! 64 per worker), so a handler's `samples` are about 1/64 of its real calls
//! and `sum_ns / samples` is its mean over those samples.
//!
//! Each worker owns an append-only lock-free row list: a worker only pushes a
//! row when it first sees a handler, and updates existing rows with relaxed
//! atomics. Metrics snapshots read the atomics without taking a lock.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::ScalarModule;

/// One row per (module allocation address, handler index), found by linear
/// search: a worker sees a handful of handlers, so this beats hashing, and the
/// module is kept in the row so names can be read back without a registry.
struct Row {
    key: (usize, usize),
    module: ScalarModule,
    next: AtomicPtr<Row>,
    samples: AtomicU64,
    sum_ns: AtomicU64,
    max_ns: AtomicU64,
}

// SAFETY: `Row` owns `ScalarModule` (`Send`), atomics, and an atomic link `next`.
unsafe impl Send for Row {}
// SAFETY: Rows are immutable after publication except for atomic counters and the atomic `next` link.
unsafe impl Sync for Row {}

impl Row {
    fn new(key: (usize, usize), module: &ScalarModule) -> Box<Self> {
        Box::new(Self {
            key,
            module: module.clone(),
            next: AtomicPtr::new(std::ptr::null_mut()),
            samples: AtomicU64::new(0),
            sum_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
        })
    }

    fn record(&self, nanos: u64) {
        self.samples.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .sum_ns
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
                Some(current.saturating_add(nanos))
            });
        self.max_ns.fetch_max(nanos, Ordering::Relaxed);
    }
}

struct WorkerTable {
    head: AtomicPtr<Row>,
}

impl WorkerTable {
    fn new() -> Self {
        Self {
            head: AtomicPtr::new(std::ptr::null_mut()),
        }
    }

    fn record(&self, module: &ScalarModule, handler: usize, nanos: u64) {
        let key = (Arc::as_ptr(&module.inner) as usize, handler);
        let mut current = self.head.load(Ordering::Acquire);
        while !current.is_null() {
            // Safety: rows are never removed while the table is alive.
            let row = unsafe { &*current };
            if row.key == key {
                row.record(nanos);
                return;
            }
            current = row.next.load(Ordering::Acquire);
        }
        let row = Box::into_raw(Row::new(key, module));
        let mut head = self.head.load(Ordering::Acquire);
        loop {
            // Safety: `row` is exclusively owned until the CAS publishes it.
            unsafe { (*row).next.store(head, Ordering::Relaxed) };
            match self
                .head
                .compare_exchange_weak(head, row, Ordering::Release, Ordering::Acquire)
            {
                Ok(_) => break,
                Err(actual) => head = actual,
            }
        }
        // Safety: the row is published and remains alive for the table lifetime.
        unsafe { (*row).record(nanos) };
    }
}

impl Drop for WorkerTable {
    fn drop(&mut self) {
        let mut current = *self.head.get_mut();
        while !current.is_null() {
            // Safety: the table owns every published row and drops alone.
            let mut row = unsafe { Box::from_raw(current) };
            current = *row.next.get_mut();
        }
    }
}

pub(super) struct HandlerLatency {
    workers: Box<[WorkerTable]>,
}

/// Aggregated sampled timing for one handler of one actor type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandlerLatencySnapshot {
    pub actor: String,
    pub handler: String,
    pub samples: u64,
    pub sum_ns: u64,
    pub max_ns: u64,
}

impl HandlerLatency {
    pub(super) fn new(workers: usize) -> Self {
        Self {
            workers: (0..workers).map(|_| WorkerTable::new()).collect(),
        }
    }

    pub(super) fn record(
        &self,
        worker: usize,
        module: &ScalarModule,
        handler: usize,
        elapsed: Duration,
    ) {
        let nanos = u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX);
        self.workers[worker].record(module, handler, nanos);
    }

    /// Sums every worker's table, one row per (actor, handler), sorted by name.
    pub(super) fn snapshot(&self) -> Vec<HandlerLatencySnapshot> {
        let mut merged: HashMap<(usize, usize), HandlerLatencySnapshot> = HashMap::new();
        for worker in &self.workers {
            let mut current = worker.head.load(Ordering::Acquire);
            while !current.is_null() {
                // Safety: rows are never removed while the table is alive.
                let row = unsafe { &*current };
                let samples = row.samples.load(Ordering::Relaxed);
                if samples != 0 {
                    let manifest = row.module.manifest();
                    let entry = merged
                        .entry(row.key)
                        .or_insert_with(|| HandlerLatencySnapshot {
                            actor: manifest.process.clone(),
                            handler: manifest.handlers.get(row.key.1).map_or_else(
                                || format!("#{}", row.key.1),
                                |handler| handler.name.clone(),
                            ),
                            samples: 0,
                            sum_ns: 0,
                            max_ns: 0,
                        });
                    entry.samples += samples;
                    entry.sum_ns = entry
                        .sum_ns
                        .saturating_add(row.sum_ns.load(Ordering::Relaxed));
                    entry.max_ns = entry.max_ns.max(row.max_ns.load(Ordering::Relaxed));
                }
                current = row.next.load(Ordering::Acquire);
            }
        }
        let mut rows: Vec<_> = merged.into_values().collect();
        // Two actor types can share a name; fold them together.
        rows.sort_by(|a, b| (&a.actor, &a.handler).cmp(&(&b.actor, &b.handler)));
        rows.dedup_by(|later, kept| {
            let same = later.actor == kept.actor && later.handler == kept.handler;
            if same {
                kept.samples += later.samples;
                kept.sum_ns = kept.sum_ns.saturating_add(later.sum_ns);
                kept.max_ns = kept.max_ns.max(later.max_ns);
            }
            same
        });
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn concurrent_snapshots_observe_all_recorded_samples() {
        let module = crate::tests::module();
        let latency = HandlerLatency::new(2);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let producer = scope.spawn(|| {
                for index in 1..=1_000u64 {
                    latency.record(index as usize % 2, &module, 0, Duration::from_nanos(index));
                }
                done.store(true, Ordering::Release);
            });
            while !done.load(Ordering::Acquire) {
                let _ = latency.snapshot();
            }
            producer.join().unwrap();
        });
        let rows = latency.snapshot();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].actor, "RuntimeFixture");
        assert_eq!(rows[0].handler, "Add");
        assert_eq!(rows[0].samples, 1_000);
        assert_eq!(rows[0].sum_ns, 500_500);
        assert_eq!(rows[0].max_ns, 1_000);
    }
}
