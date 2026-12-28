//! Execution path & coroutine stack-pool measurement probe (P0).
//!
//! Measures separately across four workloads:
//!   1. `short_scalar`: bounded short handlers (`counter.wings`) -> direct hit rate & zero stacks.
//!   2. `fairness_mixed`: long loops + heartbeat (`beam-fairness.wings`) -> direct vs fiber runs,
//!      preemption suspends, fiber resumes, heartbeat p99, stack pool residency.
//!   3. `inflight_asks`: high in-flight `.ask` fan-out (`ask-load.wings`) -> compares peak
//!      in-flight requests against actual stack pool residency (proving pending requests do not
//!      pin coroutine stacks).
//!   4. `stack_quota_rejection`: tight stack byte budget under concurrent long loops -> records
//!      stack-pool quota rejections and verifies full refund on exit.
//!
//! Plus `corosensei_switch_cpu`: raw 256 KiB coroutine resume/suspend roundtrip CPU ns.
//!
//! Usage:
//!   scheduler_exec_paths --counter ART --fairness ART --ask-load ART

use std::hint::black_box;
use std::path::Path;
use std::time::{Duration, Instant};

use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, CoroutineResult};
use serde_json::json;
use wings_runtime::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    WingsAllocator, global_allocator_stats, sample_process_memory,
};
#[cfg(feature = "transfer-probe")]
use wings_runtime::{StackPoolProbeStats, stack_pool_probe_stats};

#[global_allocator]
static ALLOCATOR: WingsAllocator = WingsAllocator::new();

fn cpu_ns() -> Result<u64, String> {
    let mut clock = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock` is a valid, aligned, writable `libc::timespec`.
    let status = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut clock) };
    if status != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(clock.tv_sec as u64 * 1_000_000_000 + clock.tv_nsec as u64)
}

fn percentile_ns(sorted: &[u64], pct: usize) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    Some(sorted[(sorted.len().saturating_sub(1) * pct) / 100])
}

#[cfg(feature = "transfer-probe")]
fn probe_delta(before: StackPoolProbeStats, after: StackPoolProbeStats) -> serde_json::Value {
    let direct = after.direct_runs.saturating_sub(before.direct_runs);
    let fiber = after.fiber_runs.saturating_sub(before.fiber_runs);
    let total = direct + fiber;
    let direct_hit_rate = if total > 0 {
        Some(direct as f64 / total as f64)
    } else {
        None
    };
    json!({
        "direct_runs": direct,
        "fiber_runs": fiber,
        "direct_hit_rate": direct_hit_rate,
        "preemption_suspends": after.preemption_suspends.saturating_sub(before.preemption_suspends),
        "effect_suspends": after.effect_suspends.saturating_sub(before.effect_suspends),
        "fiber_resumes": after.fiber_resumes.saturating_sub(before.fiber_resumes),
        "stack_cache_hits": after.cache_hits.saturating_sub(before.cache_hits),
        "stack_fresh_allocs": after.fresh_allocs.saturating_sub(before.fresh_allocs),
        "stack_evictions": after.evictions.saturating_sub(before.evictions),
        "stack_page_reclaims": after.page_reclaims.saturating_sub(before.page_reclaims),
        "stack_page_reclaim_bytes": after.page_reclaim_bytes.saturating_sub(before.page_reclaim_bytes),
        "stack_quota_rejections": after.quota_rejections.saturating_sub(before.quota_rejections),
        "stack_current_active_end": after.current_active,
        "stack_peak_active_global": after.peak_active,
        "stack_current_cached_end": after.current_cached,
        "stack_peak_cached_global": after.peak_cached,
        "stack_current_reserved_bytes_end": after.current_reserved_bytes,
        "stack_peak_reserved_bytes_global": after.peak_reserved_bytes,
    })
}

fn measure_corosensei_switch() -> Result<(), String> {
    let stack = DefaultStack::new(256 * 1024).map_err(|e| e.to_string())?;
    let mut coro = Coroutine::with_stack(stack, |yielder, mut seq: u64| {
        while seq != 0 {
            seq = yielder.suspend(seq + 1);
        }
    });
    assert!(matches!(coro.resume(1), CoroutineResult::Yield(2)));
    for s in 1..=10_000u64 {
        assert!(matches!(coro.resume(black_box(s)), CoroutineResult::Yield(v) if v == s + 1));
    }
    let rounds = 2_000_000u64;
    let c0 = cpu_ns()?;
    let t0 = Instant::now();
    for s in 1..=rounds {
        assert!(matches!(coro.resume(black_box(s)), CoroutineResult::Yield(v) if v == s + 1));
    }
    let wall_ns = t0.elapsed().as_nanos() as u64;
    let cpu_elapsed_ns = cpu_ns()? - c0;
    assert!(matches!(coro.resume(0), CoroutineResult::Return(())));
    drop(coro);
    println!(
        "{}",
        json!({
            "scenario": "corosensei_switch_256k",
            "probe_enabled": cfg!(feature = "transfer-probe"),
            "rounds": rounds,
            "wall_ns_per_roundtrip": wall_ns as f64 / rounds as f64,
            "cpu_ns_per_roundtrip": cpu_elapsed_ns as f64 / rounds as f64,
        })
    );
    Ok(())
}

fn measure_short_scalar(counter_art: &Path) -> Result<(), String> {
    let limits = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 4096,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(limits);
    // SAFETY: `counter_art` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(counter_art, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 32,
            requests: 256,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let pid = handle.spawn(
        &module,
        Resources {
            bytes: 4 << 20,
            processes: 1,
            messages: 256,
            requests: 256,
        },
    )?;
    let inc = module.handler("inc")?;
    let get = module.handler("get")?;

    // Warmup
    {
        let mut w = handle.request(pid, &inc, &[1], 1000, Duration::from_secs(3))?;
        let _ = w.wait(Duration::from_secs(3))?;
    }

    let rss_before = sample_process_memory().map(|m| m.resident_bytes);
    let fp_before = sample_process_memory().map(|m| m.footprint_bytes);
    let heap_before = global_allocator_stats().usable_bytes;
    #[cfg(feature = "transfer-probe")]
    let probe_before = stack_pool_probe_stats();
    let c0 = cpu_ns()?;
    let t0 = Instant::now();
    let ops = 10_000u64;
    for _ in 0..ops {
        let mut r = handle.request(pid, &inc, &[1], 1000, Duration::from_secs(3))?;
        if !matches!(
            r.wait(Duration::from_secs(3))?,
            Some(RequestOutcome::Reply(_))
        ) {
            return Err("short scalar inc failed".into());
        }
    }
    let wall_ns = t0.elapsed().as_nanos() as u64;
    let cpu_elapsed = cpu_ns()? - c0;
    #[cfg(feature = "transfer-probe")]
    let probe_after = stack_pool_probe_stats();
    let rss_after = sample_process_memory().map(|m| m.resident_bytes);
    let fp_after = sample_process_memory().map(|m| m.footprint_bytes);
    let heap_after = global_allocator_stats().usable_bytes;

    drop((inc, get, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!("short_scalar leak: {:?}", runtime.used()));
    }
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut out = json!({
        "scenario": "short_scalar",
        "probe_enabled": cfg!(feature = "transfer-probe"),
        "ops": ops,
        "wall_ns_per_op": wall_ns as f64 / ops as f64,
        "cpu_ns_per_op": cpu_elapsed as f64 / ops as f64,
        "heap_delta_bytes": heap_after.saturating_sub(heap_before),
        "rss_delta_bytes": rss_before.zip(rss_after).map(|(a, b)| b as i64 - a as i64),
        "footprint_delta_bytes": fp_before.zip(fp_after).map(|(a, b)| b as i64 - a as i64),
        "runtime_exit_bytes": runtime.used().bytes,
    });
    #[cfg(feature = "transfer-probe")]
    {
        out["exec_probe"] = probe_delta(probe_before, probe_after);
    }
    println!("{out}");
    Ok(())
}

fn measure_fairness_mixed(fairness_art: &Path) -> Result<(), String> {
    let limits = Resources {
        bytes: 256 << 20,
        processes: 64,
        messages: 4096,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(limits);
    // SAFETY: `fairness_art` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(fairness_art, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 64,
            requests: 256,
            slice_steps: 20_000,
            quantum: Duration::from_micros(500),
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let actor_lim = Resources {
        bytes: 8 << 20,
        processes: 1,
        messages: 256,
        requests: 64,
    };
    let configure = module.handler("configure")?;
    let cpu_h = module.handler("cpu")?;
    let pulse_h = module.handler("pulse")?;

    let mut cpu_pids = Vec::new();
    for i in 0..8i64 {
        let pid = handle.spawn_with_heap(&module, actor_lim, 64)?;
        let mut r = handle.request(pid, &configure, &[i], 10_000, Duration::from_secs(3))?;
        let _ = r.wait(Duration::from_secs(3))?;
        cpu_pids.push(pid);
    }
    let hb_pid = handle.spawn_with_heap(&module, actor_lim, 64)?;
    {
        let mut r = handle.request(hb_pid, &configure, &[99], 10_000, Duration::from_secs(3))?;
        let _ = r.wait(Duration::from_secs(3))?;
    }

    let rss_before = sample_process_memory().map(|m| m.resident_bytes);
    let fp_before = sample_process_memory().map(|m| m.footprint_bytes);
    #[cfg(feature = "transfer-probe")]
    let probe_before = stack_pool_probe_stats();
    let c0 = cpu_ns()?;
    let t0 = Instant::now();

    // Launch 8 concurrent long-running CPU loops (1M steps each, slice=20k -> ~50 slices each).
    let mut cpu_reqs = Vec::new();
    for (idx, &pid) in cpu_pids.iter().enumerate() {
        for rep in 0..4i64 {
            cpu_reqs.push(handle.request(
                pid,
                &cpu_h,
                &[rep * 8 + idx as i64, 0, 0, 0],
                20_000_000,
                Duration::from_secs(10),
            )?);
        }
    }

    // Interleave heartbeat pulses while CPU loops are running and preempting.
    let mut hb_ns = Vec::new();
    for seq in 0..400i64 {
        let ht0 = Instant::now();
        let mut hr = handle.request(
            hb_pid,
            &pulse_h,
            &[seq, 0, 0, 0],
            10_000,
            Duration::from_secs(5),
        )?;
        if !matches!(
            hr.wait(Duration::from_secs(5))?,
            Some(RequestOutcome::Reply(_))
        ) {
            return Err("heartbeat pulse failed".into());
        }
        hb_ns.push(ht0.elapsed().as_nanos() as u64);
    }

    let mut cpu_completed = 0u64;
    for mut req in cpu_reqs {
        if matches!(
            req.wait(Duration::from_secs(10))?,
            Some(RequestOutcome::Reply(1_000_000))
        ) {
            cpu_completed += 1;
        } else {
            return Err("cpu loop did not return 1_000_000".into());
        }
    }

    let wall_ns = t0.elapsed().as_nanos() as u64;
    let cpu_elapsed = cpu_ns()? - c0;
    #[cfg(feature = "transfer-probe")]
    let probe_after = stack_pool_probe_stats();
    let rss_after = sample_process_memory().map(|m| m.resident_bytes);
    let fp_after = sample_process_memory().map(|m| m.footprint_bytes);
    hb_ns.sort_unstable();

    drop((configure, cpu_h, pulse_h, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!("fairness_mixed leak: {:?}", runtime.used()));
    }
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut out = json!({
        "scenario": "fairness_mixed",
        "probe_enabled": cfg!(feature = "transfer-probe"),
        "cpu_tasks_completed": cpu_completed,
        "heartbeat_samples": hb_ns.len(),
        "heartbeat_p50_ns": percentile_ns(&hb_ns, 50),
        "heartbeat_p99_ns": percentile_ns(&hb_ns, 99),
        "wall_ms": wall_ns as f64 / 1_000_000.0,
        "cpu_ms": cpu_elapsed as f64 / 1_000_000.0,
        "rss_delta_bytes": rss_before.zip(rss_after).map(|(a, b)| b as i64 - a as i64),
        "footprint_delta_bytes": fp_before.zip(fp_after).map(|(a, b)| b as i64 - a as i64),
        "runtime_exit_bytes": runtime.used().bytes,
    });
    #[cfg(feature = "transfer-probe")]
    {
        out["exec_probe"] = probe_delta(probe_before, probe_after);
    }
    println!("{out}");
    Ok(())
}

fn measure_inflight_asks(ask_art: &Path) -> Result<(), String> {
    let limits = Resources {
        bytes: 512 << 20,
        processes: 128,
        messages: 16_384,
        requests: 8_192,
    };
    let runtime = ResourceAccount::runtime(limits);
    // SAFETY: `ask_art` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(ask_art, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 128,
            requests: 8_192,
            slice_steps: 20_000,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    handle.set_actor_policy(
        &module,
        wings_runtime::ActorSpawnPolicy {
            heap_records: Some(64),
            limits: Some(Resources {
                bytes: 16 << 20,
                processes: 1,
                messages: 1024,
                requests: 1024,
            }),
            outbound_tcp_policy: None,
        },
    )?;
    let caller_lim = Resources {
        bytes: 16 << 20,
        processes: 1,
        messages: 4096,
        requests: 4096,
    };
    let fire = module.handler("fire")?;
    let done = module.handler("done")?;
    let fences = module.handler("fences")?;

    let mut callers = Vec::new();
    for _ in 0..10 {
        callers.push(handle.spawn_with_heap(&module, caller_lim, 64)?);
    }
    let rss_before = sample_process_memory().map(|m| m.resident_bytes);
    let fp_before = sample_process_memory().map(|m| m.footprint_bytes);
    #[cfg(feature = "transfer-probe")]
    let probe_before = stack_pool_probe_stats();
    let c0 = cpu_ns()?;
    let t0 = Instant::now();

    let mut pending_fire = Vec::new();
    for &caller in &callers {
        pending_fire.push(handle.request(
            caller,
            &fire,
            &[200, 2000, 1000, 200, 1],
            5_000_000,
            Duration::from_secs(10),
        )?);
    }
    let mut fired_total = 0i64;
    for mut req in pending_fire {
        if let Some(RequestOutcome::Reply(n)) = req.wait(Duration::from_secs(10))? {
            fired_total += n;
        }
    }

    let mut peak_requests_active = 0usize;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let m = handle.metrics();
        peak_requests_active = peak_requests_active.max(m.requests_active);
        let mut completed = 0i64;
        let mut fence_done = 0i64;
        for &caller in &callers {
            let mut r1 = handle.request(caller, &done, &[], 1000, Duration::from_secs(3))?;
            if let Some(RequestOutcome::Reply(v)) = r1.wait(Duration::from_secs(3))? {
                completed += v;
            }
            let mut r2 = handle.request(caller, &fences, &[], 1000, Duration::from_secs(3))?;
            if let Some(RequestOutcome::Reply(v)) = r2.wait(Duration::from_secs(3))? {
                fence_done += v;
            }
        }
        if completed == fired_total && fence_done == callers.len() as i64 {
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!("inflight_asks timeout: {completed}/{fired_total}"));
        }
        std::thread::sleep(Duration::from_millis(1));
    }

    let wall_ns = t0.elapsed().as_nanos() as u64;
    let cpu_elapsed = cpu_ns()? - c0;
    #[cfg(feature = "transfer-probe")]
    let probe_after = stack_pool_probe_stats();
    let rss_after = sample_process_memory().map(|m| m.resident_bytes);
    let fp_after = sample_process_memory().map(|m| m.footprint_bytes);

    drop((fire, done, fences, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!("inflight_asks leak: {:?}", runtime.used()));
    }
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut out = json!({
        "scenario": "inflight_asks",
        "probe_enabled": cfg!(feature = "transfer-probe"),
        "asks_fired": fired_total,
        "peak_requests_active_sampled": peak_requests_active,
        "wall_ms": wall_ns as f64 / 1_000_000.0,
        "cpu_ms": cpu_elapsed as f64 / 1_000_000.0,
        "rss_delta_bytes": rss_before.zip(rss_after).map(|(a, b)| b as i64 - a as i64),
        "footprint_delta_bytes": fp_before.zip(fp_after).map(|(a, b)| b as i64 - a as i64),
        "runtime_exit_bytes": runtime.used().bytes,
    });
    #[cfg(feature = "transfer-probe")]
    {
        out["exec_probe"] = probe_delta(probe_before, probe_after);
    }
    println!("{out}");
    Ok(())
}

fn measure_stack_quota_rejection(fairness_art: &Path) -> Result<(), String> {
    // Probe exact base quota needed for module + scheduler + 8 actors, then give the
    // tenant headroom for at most 2 concurrent 272 KiB stacks (~600 KiB) so 8
    // concurrent long-running CPU loops trigger stack-pool quota rejections.
    let probe_lim = Resources {
        bytes: 64 << 20,
        processes: 32,
        messages: 512,
        requests: 64,
    };
    let probe_rt = ResourceAccount::runtime(probe_lim);
    // SAFETY: `fairness_art` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `probe_rt`.
    let probe_mod = unsafe { ScalarModule::load_accounted(fairness_art, &probe_rt) }?;
    let probe_tenant = probe_rt.tenant_accounted(probe_lim)?;
    let probe_sched = Scheduler::new(
        &probe_tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 64,
            slice_steps: 5_000,
            quantum: Duration::from_micros(200),
            ..SchedulerConfig::default()
        },
    )?;
    let probe_handle = probe_sched.handle();
    let actor_lim = Resources {
        bytes: 400 << 10,
        processes: 1,
        messages: 32,
        requests: 32,
    };
    for _ in 0..8 {
        let _ = probe_handle.spawn_with_heap(&probe_mod, actor_lim, 32)?;
    }
    let runtime_base_bytes = probe_rt.used().bytes;
    let tenant_base_bytes = probe_tenant.used().bytes;
    drop((probe_handle, probe_sched, probe_tenant, probe_mod, probe_rt));

    let headroom = 600 << 10;
    let limits = Resources {
        bytes: runtime_base_bytes + headroom + (256 << 10),
        processes: 32,
        messages: 512,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(limits);
    // SAFETY: `fairness_art` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(fairness_art, &runtime) }?;
    let tenant = runtime.tenant_accounted(Resources {
        bytes: tenant_base_bytes + headroom,
        processes: 32,
        messages: 512,
        requests: 64,
    })?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 16,
            requests: 64,
            slice_steps: 5_000,
            quantum: Duration::from_micros(200),
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let cpu_h = module.handler("cpu")?;
    let mut pids = Vec::new();
    for _ in 0..8 {
        pids.push(handle.spawn_with_heap(&module, actor_lim, 32)?);
    }

    #[cfg(feature = "transfer-probe")]
    let probe_before = stack_pool_probe_stats();
    let mut pending = Vec::new();
    let mut submit_rejected = 0u64;
    for (i, &pid) in pids.iter().enumerate() {
        match handle.request(
            pid,
            &cpu_h,
            &[i as i64, 0, 0, 0],
            20_000_000,
            Duration::from_millis(400),
        ) {
            Ok(req) => pending.push(req),
            Err(_) => submit_rejected += 1,
        }
    }
    let mut replied = 0u64;
    let mut failed = 0u64;
    let mut timed_out = 0u64;
    for mut req in pending {
        match req.wait(Duration::from_secs(2))? {
            Some(RequestOutcome::Reply(_)) => replied += 1,
            Some(RequestOutcome::Failed) => failed += 1,
            Some(RequestOutcome::TimedOut) | None => timed_out += 1,
            _ => failed += 1,
        }
    }
    let _ = handle.drain(Duration::from_secs(2));
    #[cfg(feature = "transfer-probe")]
    let probe_after = stack_pool_probe_stats();
    let metrics = handle.metrics();
    drop((cpu_h, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!("stack_quota_rejection leak: {:?}", runtime.used()));
    }
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut out = json!({
        "scenario": "stack_quota_rejection",
        "probe_enabled": cfg!(feature = "transfer-probe"),
        "actors": pids.len(),
        "submit_rejected": submit_rejected,
        "replied": replied,
        "failed": failed,
        "timed_out": timed_out,
        "metrics_failed_messages": metrics.failed_messages,
        "metrics_rejected_messages": metrics.rejected_messages,
        "runtime_exit_bytes": runtime.used().bytes,
    });
    #[cfg(feature = "transfer-probe")]
    {
        out["exec_probe"] = probe_delta(probe_before, probe_after);
    }
    println!("{out}");
    Ok(())
}

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 6
        || args[0] != "--counter"
        || args[2] != "--fairness"
        || args[4] != "--ask-load"
    {
        return Err(
            "usage: scheduler_exec_paths --counter ART --fairness ART --ask-load ART".into(),
        );
    }
    measure_corosensei_switch()?;
    measure_short_scalar(Path::new(&args[1]))?;
    measure_fairness_mixed(Path::new(&args[3]))?;
    measure_inflight_asks(Path::new(&args[5]))?;
    measure_stack_quota_rejection(Path::new(&args[3]))?;
    Ok(())
}
