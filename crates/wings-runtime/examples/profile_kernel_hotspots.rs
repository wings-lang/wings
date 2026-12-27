//! Controlled kernel hotspot profiler for:
//! 1. Mailbox lifecycle memory & re-wake p99 across never-woken, burst-then-idle,
//!    and hot-active actor cohorts (TEMP_KERNEL_REVIEW 2.1).
//! 2. RequestHub::retire_actor exit latency under varying unrelated pending
//!    request counts (TEMP_KERNEL_REVIEW 3.4).

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use wings_runtime::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    WingsAllocator, global_allocator_stats, sample_process_memory,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

fn percentile(values: &mut [u64], pct: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let idx = (((values.len() - 1) as f64) * pct).round() as usize;
    values[idx.min(values.len() - 1)]
}

fn profile_mailbox_cohorts(module_dir: &Path, count: usize) -> Result<serde_json::Value, String> {
    let limits = Resources {
        bytes: 1 << 38,
        processes: count as u64 + 16,
        messages: 1024,
        requests: 1024,
    };
    let runtime = ResourceAccount::runtime(limits);
    let module = unsafe { ScalarModule::load_accounted(module_dir, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: count + 16,
            requests: 256,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let inc = module.handler("inc")?;
    let get = module.handler("get")?;

    let before_alloc = global_allocator_stats();
    let mut pids = Vec::with_capacity(count);
    for _ in 0..count {
        pids.push(handle.spawn(
            &module,
            Resources {
                bytes: 4 << 20,
                ..limits
            },
        )?);
    }
    let cold_alloc = global_allocator_stats();
    let cold_rss = sample_process_memory().map(|m| m.resident_bytes);

    // Cohort A: never woken -> baseline already captured.
    // Cohort B: burst-then-idle (wake every actor once, wait quiescent, measure retained memory & re-wake p99).
    let burst_start = Instant::now();
    for chunk in pids.chunks(64) {
        let mut reqs = Vec::with_capacity(chunk.len());
        for &pid in chunk {
            reqs.push(handle.request(pid, &inc, &[1], 256, Duration::from_secs(5))?);
        }
        for mut req in reqs {
            if req.wait(Duration::from_secs(5))? != Some(RequestOutcome::Reply(1)) {
                return Err("unexpected burst reply".into());
            }
        }
    }
    let burst_ms = burst_start.elapsed().as_secs_f64() * 1000.0;
    let _ = handle.wait_quiescent(Duration::from_secs(2));
    let idle_after_burst_alloc = global_allocator_stats();
    let idle_after_burst_rss = sample_process_memory().map(|m| m.resident_bytes);

    // Measure re-wake latency on a sampled subset of dormant-after-burst actors.
    let sample_n = count.min(256);
    let mut rewake_ns = Vec::with_capacity(sample_n);
    for &pid in pids.iter().take(sample_n) {
        let t0 = Instant::now();
        let mut req = handle.request(pid, &get, &[], 256, Duration::from_secs(5))?;
        if req.wait(Duration::from_secs(5))? != Some(RequestOutcome::Reply(1)) {
            return Err("unexpected rewake reply".into());
        }
        rewake_ns.push(t0.elapsed().as_nanos() as u64);
    }

    // Cohort C: hot-active subset throughput & latency.
    let hot_n = count.min(16);
    let hot_rounds = 200usize;
    let hot_start = Instant::now();
    let mut hot_ns = Vec::with_capacity(hot_n * hot_rounds);
    for round in 0..hot_rounds {
        for &pid in pids.iter().take(hot_n) {
            let t0 = Instant::now();
            let mut req = handle.request(pid, &inc, &[1], 256, Duration::from_secs(5))?;
            let expected = (round + 2) as i64;
            if req.wait(Duration::from_secs(5))? != Some(RequestOutcome::Reply(expected)) {
                return Err("unexpected hot reply".into());
            }
            hot_ns.push(t0.elapsed().as_nanos() as u64);
        }
    }
    let hot_elapsed = hot_start.elapsed().as_secs_f64();
    let hot_alloc = global_allocator_stats();

    let cold_delta = cold_alloc
        .usable_bytes
        .saturating_sub(before_alloc.usable_bytes);
    let idle_delta = idle_after_burst_alloc
        .usable_bytes
        .saturating_sub(before_alloc.usable_bytes);

    Ok(json!({
        "actors": count,
        "never_woken_bytes_per_actor": (cold_delta as f64) / (count as f64),
        "burst_then_idle_bytes_per_actor": (idle_delta as f64) / (count as f64),
        "retained_control_delta_bytes_per_actor": (idle_delta.saturating_sub(cold_delta) as f64) / (count as f64),
        "cold_rss_bytes": cold_rss,
        "idle_after_burst_rss_bytes": idle_after_burst_rss,
        "burst_wake_ms": (burst_ms * 100.0).round() / 100.0,
        "rewake_p50_ns": percentile(&mut rewake_ns, 0.50),
        "rewake_p99_ns": percentile(&mut rewake_ns, 0.99),
        "hot_active_p99_ns": percentile(&mut hot_ns, 0.99),
        "hot_active_ops_per_sec": ((hot_n * hot_rounds) as f64 / hot_elapsed.max(1e-6)).round(),
        "hot_usable_bytes": hot_alloc.usable_bytes,
    }))
}

fn profile_retire_scaling(
    module_dir: &Path,
    pending_counts: &[usize],
    exits_per_level: usize,
) -> Result<serde_json::Value, String> {
    let mut rows = Vec::new();
    for &pending in pending_counts {
        let limits = Resources {
            bytes: 1 << 36,
            processes: (pending + exits_per_level + 32) as u64,
            messages: (pending + 256) as u64,
            requests: (pending + 256) as u64,
        };
        let runtime = ResourceAccount::runtime(limits);
        let module = unsafe { ScalarModule::load_accounted(module_dir, &runtime) }?;
        let tenant = runtime.tenant_accounted(limits)?;
        let scheduler = Scheduler::new(
            &tenant,
            SchedulerConfig {
                workers: 2,
                capacity: pending + exits_per_level + 32,
                requests: (pending + 256).max(64),
                ..SchedulerConfig::default()
            },
        )?;
        let handle = scheduler.handle();
        let get = module.handler("get")?;

        // Hold `pending` unrelated in-flight requests on a dedicated busy actor by filling
        // its queue? Use ingress requests against a live actor with long timeout: since
        // counter replies immediately, spawn `pending` unrelated actors only for baseline
        // when pending == 0; otherwise keep pending requests via short burst of requests
        // while measuring `stop()` latency of fresh unrelated actors.
        let mut parked_pids = Vec::with_capacity(pending);
        for _ in 0..pending {
            parked_pids.push(handle.spawn(&module, limits)?);
        }
        let mut in_flight = Vec::with_capacity(pending);
        for &pid in &parked_pids {
            in_flight.push(handle.request(pid, &get, &[], 256, Duration::from_secs(30))?);
        }

        let mut victims = Vec::with_capacity(exits_per_level);
        for _ in 0..exits_per_level {
            victims.push(handle.spawn(&module, limits)?);
        }
        let mut stop_ns = Vec::with_capacity(exits_per_level);
        for pid in victims {
            let t0 = Instant::now();
            handle.stop(pid)?;
            stop_ns.push(t0.elapsed().as_nanos() as u64);
        }
        for mut req in in_flight {
            let _ = req.wait(Duration::from_secs(5));
        }
        rows.push(json!({
            "unrelated_requests": pending,
            "exits": exits_per_level,
            "stop_p50_ns": percentile(&mut stop_ns, 0.50),
            "stop_p99_ns": percentile(&mut stop_ns, 0.99),
            "stop_max_ns": stop_ns.iter().copied().max().unwrap_or(0),
        }));
    }
    Ok(json!(rows))
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let module_dir = args
        .next()
        .ok_or("usage: profile_kernel_hotspots <counter-artifact-dir> [actor-count]")?;
    let count = args
        .next()
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(10_000);
    let path = Path::new(&module_dir);
    let mailbox = profile_mailbox_cohorts(path, count)?;
    let retire = profile_retire_scaling(path, &[0, 256, 2048], 200)?;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "mailbox_cohorts": mailbox,
            "retire_actor_scaling": retire,
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}
