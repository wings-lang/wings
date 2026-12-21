//! P1.1 multi-threaded three-phase barrier tests for quota oversell and leak detection.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Barrier, Mutex};
use std::thread;

use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Dim4 {
    bytes: u128,
    processes: u128,
    messages: u128,
    requests: u128,
}

impl Dim4 {
    fn from_resources(r: Resources) -> Self {
        Self {
            bytes: u128::from(r.bytes),
            processes: u128::from(r.processes),
            messages: u128::from(r.messages),
            requests: u128::from(r.requests),
        }
    }

    fn add(self, other: Self) -> Self {
        Self {
            bytes: self.bytes + other.bytes,
            processes: self.processes + other.processes,
            messages: self.messages + other.messages,
            requests: self.requests + other.requests,
        }
    }

    fn sub(self, other: Self) -> Self {
        Self {
            bytes: self.bytes - other.bytes,
            processes: self.processes - other.processes,
            messages: self.messages - other.messages,
            requests: self.requests - other.requests,
        }
    }

    fn le(self, limit: Self) -> bool {
        self.bytes <= limit.bytes
            && self.processes <= limit.processes
            && self.messages <= limit.messages
            && self.requests <= limit.requests
    }
}

#[derive(Clone, Debug)]
struct EventRecord {
    thread_id: usize,
    shard_id: usize,
    phase: &'static str,
    account_idx: usize,
    requested: Resources,
    succeeded: bool,
}

fn format_trace(events: &[EventRecord]) -> String {
    let mut out = String::new();
    for (seq, ev) in events.iter().enumerate() {
        use std::fmt::Write;
        let _ = writeln!(
            out,
            "  #{seq}: tid={} shard={} phase={} acct={} req={:?} ok={}",
            ev.thread_id, ev.shard_id, ev.phase, ev.account_idx, ev.requested, ev.succeeded
        );
    }
    out
}

/// Read-only inspection of central counters and shard credits without calling `drain_credits()`.
/// Must only be called at a quiescent barrier where no thread is mutating accounts.
fn inspect_quiescent(account: &ResourceAccount) -> (Dim4, Dim4) {
    let w0 = account.node.used[0].load(Ordering::Acquire);
    let w1 = account.node.used[1].load(Ordering::Acquire);
    let central = Dim4 {
        bytes: u128::from(packed_bytes(w0)),
        processes: u128::from(counted_processes(w1)),
        messages: u128::from(packed_messages(w0)),
        requests: u128::from(counted_requests(w1)),
    };
    let mut credits = Dim4::default();
    if let Some(shards) = account.credits() {
        for shard in shards.iter() {
            let s0 = shard.0.load(Ordering::Acquire);
            let s1 = shard.1.load(Ordering::Acquire);
            credits.bytes += u128::from(packed_bytes(s0));
            credits.messages += u128::from(packed_messages(s0));
            credits.requests += u128::from(s1);
        }
    }
    (central, credits)
}

fn dim_amount(dim: usize, amount: u64) -> Resources {
    match dim {
        0 => Resources {
            bytes: amount,
            ..Resources::default()
        },
        1 => Resources {
            processes: amount,
            ..Resources::default()
        },
        2 => Resources {
            messages: amount,
            ..Resources::default()
        },
        _ => Resources {
            requests: amount,
            ..Resources::default()
        },
    }
}

/// Runs a single three-phase barrier round (Contend -> Hold -> Cross-thread Release)
/// for `workers` threads targeting `worker_targets[i]` in `accounts`.
fn run_three_phase_round(
    label: &str,
    accounts: &[ResourceAccount],
    parents: &[Option<usize>],
    baselines: &[Dim4],
    worker_targets: &[usize],
    request_amount: Resources,
    attempts_per_worker: usize,
) {
    let n = worker_targets.len();
    let start_barrier = Barrier::new(n + 1);
    let hold_barrier = Barrier::new(n + 1);
    let release_barrier = Barrier::new(n + 1);
    let events: Mutex<Vec<EventRecord>> = Mutex::new(Vec::new());
    // Held tickets are placed here during Hold and rotated across threads for Release.
    let handoff: Mutex<Vec<Vec<Reservation>>> = Mutex::new((0..n).map(|_| Vec::new()).collect());

    thread::scope(|scope| {
        let handles: Vec<_> = (0..n)
            .map(|tid| {
                let target_idx = worker_targets[tid];
                let target = &accounts[target_idx];
                let start_barrier = &start_barrier;
                let hold_barrier = &hold_barrier;
                let release_barrier = &release_barrier;
                let events = &events;
                let handoff = &handoff;
                scope.spawn(move || {
                    let shard_id = thread_credit_shard();
                    start_barrier.wait();
                    // Phase 1: Contend
                    let mut held = Vec::new();
                    for _ in 0..attempts_per_worker {
                        match target.reserve_checked(request_amount) {
                            Ok(ticket) => {
                                held.push(ticket);
                                events.lock().unwrap().push(EventRecord {
                                    thread_id: tid,
                                    shard_id,
                                    phase: "contend",
                                    account_idx: target_idx,
                                    requested: request_amount,
                                    succeeded: true,
                                });
                            }
                            Err(_) => {
                                events.lock().unwrap().push(EventRecord {
                                    thread_id: tid,
                                    shard_id,
                                    phase: "contend",
                                    account_idx: target_idx,
                                    requested: request_amount,
                                    succeeded: false,
                                });
                            }
                        }
                    }
                    // Hand off to next thread (cross-thread release) before Hold barrier.
                    let dst_slot = (tid + 1) % n;
                    handoff.lock().unwrap()[dst_slot].extend(held);
                    hold_barrier.wait();
                    // Phase 2: Hold (coordinator inspects quiescent state while workers wait)
                    release_barrier.wait();
                    // Phase 3: Cross-thread Release
                    let to_drop = std::mem::take(&mut handoff.lock().unwrap()[tid]);
                    drop(to_drop);
                })
            })
            .collect();

        start_barrier.wait();
        hold_barrier.wait();

        // Quiescent Hold inspection: no worker is modifying any account.
        let trace = events.lock().unwrap().clone();
        let mut expected_held = vec![Dim4::default(); accounts.len()];
        for ev in &trace {
            if ev.succeeded {
                let amt = Dim4::from_resources(ev.requested);
                let mut cur = Some(ev.account_idx);
                while let Some(idx) = cur {
                    expected_held[idx] = expected_held[idx].add(amt);
                    cur = parents[idx];
                }
            }
        }
        for (idx, account) in accounts.iter().enumerate() {
            let expected = baselines[idx].add(expected_held[idx]);
            let limit = Dim4::from_resources(account.limit());
            assert!(
                expected.le(limit),
                "{label}: OVERSELL detected during Hold on account {idx} ({:?}): expected={expected:?} > limit={limit:?}\n{}\n",
                account.level(),
                format_trace(&trace)
            );
            let (central, credits) = inspect_quiescent(account);
            assert!(
                central.bytes >= credits.bytes
                    && central.messages >= credits.messages
                    && central.requests >= credits.requests,
                "{label}: credits exceed central during Hold on account {idx}: central={central:?} credits={credits:?}\n{}\n",
                format_trace(&trace)
            );
            let net = central.sub(credits);
            assert_eq!(
                net,
                expected,
                "{label}: continuous reconciliation mismatch during Hold on account {idx}: central={central:?} credits={credits:?}\n{}\n",
                format_trace(&trace)
            );
        }

        release_barrier.wait();
        for h in handles {
            h.join().unwrap();
        }
    });

    // Post-release quiescent check: drain credits and verify return to baseline.
    for (idx, account) in accounts.iter().enumerate() {
        let used = Dim4::from_resources(account.used());
        assert_eq!(
            used,
            baselines[idx],
            "{label}: LEAK detected after Release on account {idx} ({:?}): used={used:?} != baseline={:?}",
            account.level(),
            baselines[idx]
        );
        let (central, credits) = inspect_quiescent(account);
        assert_eq!(
            credits,
            Dim4::default(),
            "{label}: non-zero shard credits after drain on account {idx}"
        );
        assert_eq!(central, baselines[idx]);
    }
}

#[test]
fn three_phase_barrier_detects_oversell_and_leaks_across_all_levels() {
    // Contention cases: two+ threads each request 60 out of 100 (or 3 out of 5), so
    // both succeeding simultaneously would oversell even if final usage returns to 0.
    for dim in 0..4 {
        // 1. Same-process contention (Process limit = 100, request = 60)
        {
            let big = Resources {
                bytes: 1 << 20,
                processes: 1000,
                messages: 1000,
                requests: 1000,
            };
            let mut p_limit = big;
            match dim {
                0 => p_limit.bytes = 100,
                1 => p_limit.processes = 100,
                2 => p_limit.messages = 100,
                _ => p_limit.requests = 100,
            }
            let rt = ResourceAccount::runtime_accounted(big).unwrap();
            let t0 = rt.tenant_accounted(big).unwrap();
            let p0 = t0.process_accounted(p_limit).unwrap();
            let accounts = [rt, t0, p0];
            let parents = [None, Some(0), Some(1)];
            let baselines: Vec<Dim4> = accounts
                .iter()
                .map(|a| Dim4::from_resources(a.used()))
                .collect();
            for round in 0..4 {
                run_three_phase_round(
                    &format!("same_process dim={dim} round={round}"),
                    &accounts,
                    &parents,
                    &baselines,
                    &[2, 2, 2, 2],
                    dim_amount(dim, 60),
                    2,
                );
            }
            // Verify full remaining capacity (100) can be re-reserved after release.
            let full = accounts[2].reserve_checked(dim_amount(dim, 100)).unwrap();
            drop(full);
        }

        // 2. Same-tenant sibling-process contention (Tenant limit = 100, Process limit = 100)
        {
            let big = Resources {
                bytes: 1 << 20,
                processes: 1000,
                messages: 1000,
                requests: 1000,
            };
            let rt = ResourceAccount::runtime_accounted(big).unwrap();
            let mut t_limit = big;
            match dim {
                0 => t_limit.bytes = 100 + 2 * arc_inner_bytes::<AccountNode>(),
                1 => t_limit.processes = 100,
                2 => t_limit.messages = 100,
                _ => t_limit.requests = 100,
            }
            let t0 = rt.tenant_accounted(t_limit).unwrap();
            let p0 = t0.process_accounted(dim_amount(dim, 100)).unwrap();
            let p1 = t0.process_accounted(dim_amount(dim, 100)).unwrap();
            let accounts = [rt, t0, p0, p1];
            let parents = [None, Some(0), Some(1), Some(1)];
            let baselines: Vec<Dim4> = accounts
                .iter()
                .map(|a| Dim4::from_resources(a.used()))
                .collect();
            for round in 0..4 {
                run_three_phase_round(
                    &format!("same_tenant dim={dim} round={round}"),
                    &accounts,
                    &parents,
                    &baselines,
                    &[2, 3, 2, 3],
                    dim_amount(dim, 60),
                    2,
                );
            }
            let full = accounts[2].reserve_checked(dim_amount(dim, 100)).unwrap();
            drop(full);
        }

        // 3. Cross-tenant contention (Runtime limit tight, Tenants & Processes generous)
        {
            let probe_rt = ResourceAccount::runtime_accounted(Resources {
                bytes: 1 << 20,
                ..Resources::default()
            })
            .unwrap();
            let bootstrap = probe_rt.used().bytes;
            drop(probe_rt);
            let tenant_meta = arc_inner_bytes::<AccountNode>() + SHARD_TABLE_BYTES as u64;
            let proc_meta = arc_inner_bytes::<AccountNode>();
            let mut rt_limit = Resources {
                bytes: bootstrap + 2 * tenant_meta + 2 * proc_meta + (1 << 18),
                processes: 1000,
                messages: 1000,
                requests: 1000,
            };
            match dim {
                0 => rt_limit.bytes = bootstrap + 2 * tenant_meta + 2 * proc_meta + 100,
                1 => rt_limit.processes = 100,
                2 => rt_limit.messages = 100,
                _ => rt_limit.requests = 100,
            }
            let generous = Resources {
                bytes: 1 << 18,
                processes: 1000,
                messages: 1000,
                requests: 1000,
            };
            let rt = ResourceAccount::runtime_accounted(rt_limit).unwrap();
            let t0 = rt.tenant_accounted(generous).unwrap();
            let t1 = rt.tenant_accounted(generous).unwrap();
            let p0 = t0.process_accounted(generous).unwrap();
            let p1 = t1.process_accounted(generous).unwrap();
            let accounts = [rt, t0, t1, p0, p1];
            let parents = [None, Some(0), Some(0), Some(1), Some(2)];
            let baselines: Vec<Dim4> = accounts
                .iter()
                .map(|a| Dim4::from_resources(a.used()))
                .collect();
            for round in 0..4 {
                run_three_phase_round(
                    &format!("cross_tenant dim={dim} round={round}"),
                    &accounts,
                    &parents,
                    &baselines,
                    &[3, 4, 3, 4],
                    dim_amount(dim, 60),
                    2,
                );
            }
            let full = accounts[3].reserve_checked(dim_amount(dim, 100)).unwrap();
            drop(full);
        }
    }
}

#[test]
fn shared_shards_batch_refill_overflow_refund_and_drain_retry() {
    // Spawn more threads than `CREDIT_SHARDS` (16) so multiple threads are guaranteed
    // to share credit shards, and verify actual shard sharing via `thread_credit_shard()`.
    const WORKERS: usize = CREDIT_SHARDS + 8;
    let limit = Resources {
        bytes: CREDIT_MAX_BYTES * 3 + 4096,
        processes: 64,
        messages: CREDIT_MAX_MESSAGES * 3 + 64,
        requests: CREDIT_MAX_REQUESTS * 3 + 16,
    };
    let rt = ResourceAccount::runtime(limit);
    let t0 = rt.tenant(limit).unwrap();
    let p0 = t0.process(limit).unwrap();
    let accounts = [rt, t0, p0];
    let parents = [None, Some(0), Some(1)];
    let baselines = [Dim4::default(); 3];

    // Record actual shard hit counts across threads to confirm shared-shard coverage.
    let shard_hits: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());
    let start = Barrier::new(WORKERS + 1);
    let hold = Barrier::new(WORKERS + 1);
    let release = Barrier::new(WORKERS + 1);
    let handoff: Mutex<Vec<Vec<Reservation>>> =
        Mutex::new((0..WORKERS).map(|_| Vec::new()).collect());
    let held_totals: Mutex<Vec<Dim4>> = Mutex::new(vec![Dim4::default(); WORKERS]);

    // Each worker issues small requests (triggering batch refills) and returns them
    // on a different thread (triggering cross-shard return & overflow refunds > 2*batch).
    let unit = Resources {
        bytes: 8 * 1024,
        messages: 32,
        requests: 4,
        processes: 0,
    };

    thread::scope(|scope| {
        let handles: Vec<_> = (0..WORKERS)
            .map(|tid| {
                let p0 = &accounts[2];
                let shard_hits = &shard_hits;
                let start = &start;
                let hold = &hold;
                let release = &release;
                let handoff = &handoff;
                let held_totals = &held_totals;
                scope.spawn(move || {
                    let shard = thread_credit_shard();
                    *shard_hits.lock().unwrap().entry(shard).or_default() += 1;
                    start.wait();
                    let mut mine = Vec::new();
                    let mut sum = Dim4::default();
                    for _ in 0..4 {
                        if let Ok(r) = p0.reserve_checked(unit) {
                            sum = sum.add(Dim4::from_resources(r.amount()));
                            mine.push(r);
                        }
                    }
                    held_totals.lock().unwrap()[tid] = sum;
                    // Send all tickets to thread 0/1 to force heavy cross-shard overflow refunds.
                    handoff.lock().unwrap()[tid % 2].extend(mine);
                    hold.wait();
                    release.wait();
                    let to_drop = std::mem::take(&mut handoff.lock().unwrap()[tid]);
                    drop(to_drop);
                })
            })
            .collect();

        start.wait();
        hold.wait();

        let hits = shard_hits.lock().unwrap().clone();
        assert!(
            hits.values().any(|&c| c >= 2),
            "expected at least two threads to share a credit shard, got {hits:?}"
        );
        let total_held = held_totals
            .lock()
            .unwrap()
            .iter()
            .copied()
            .fold(Dim4::default(), Dim4::add);
        for (idx, account) in accounts.iter().enumerate() {
            let cap = Dim4::from_resources(account.limit());
            assert!(
                total_held.le(cap),
                "shared-shard Hold OVERSELL on account {idx}: held={total_held:?} > limit={cap:?}"
            );
            let (central, credits) = inspect_quiescent(account);
            assert_eq!(
                central.sub(credits),
                total_held,
                "shared-shard Hold reconciliation mismatch on account {idx}: central={central:?} credits={credits:?}"
            );
        }

        release.wait();
        for h in handles {
            h.join().unwrap();
        }
    });

    // Without calling `used()` first, immediately reserve the exact full limit from a fresh
    // thread to verify `drain_credits()` retry reclaims cached credits across all shards.
    let full_probe = thread::spawn({
        let p0 = accounts[2].clone();
        move || {
            let b = p0
                .reserve_checked(Resources {
                    bytes: limit.bytes,
                    messages: limit.messages,
                    ..Resources::default()
                })
                .expect("drain-retry must reclaim cached bytes+messages credits");
            let r = p0
                .reserve_checked(Resources {
                    requests: limit.requests,
                    ..Resources::default()
                })
                .expect("drain-retry must reclaim cached requests credits");
            (b, r)
        }
    })
    .join()
    .unwrap();
    drop(full_probe);

    let mut seen_shards = BTreeSet::new();
    for &s in shard_hits.lock().unwrap().keys() {
        seen_shards.insert(s);
    }
    assert!(seen_shards.len() >= 2);

    for (idx, account) in accounts.iter().enumerate() {
        let used = Dim4::from_resources(account.used());
        assert_eq!(
            used, baselines[idx],
            "account {idx} leaked after drain-retry"
        );
        let (central, credits) = inspect_quiescent(account);
        assert_eq!(credits, Dim4::default());
        assert_eq!(central, baselines[idx]);
        let _ = parents[idx];
    }
}
