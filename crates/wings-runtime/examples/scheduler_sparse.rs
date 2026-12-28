use std::path::Path;
use std::time::Duration;

use serde_json::json;
#[cfg(feature = "transfer-probe")]
use wings_runtime::stack_pool_probe_stats;
use wings_runtime::{
    IngressRequest, MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule,
    Scheduler, SchedulerConfig, WingsAllocator, global_allocator_stats, sample_process_memory,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

const COUNTS: [usize; 4] = [1000, 10000, 100_000, 1_000_000];

fn limits(count: usize) -> Resources {
    Resources {
        bytes: 1 << 40,
        processes: count as u64 + 1,
        messages: 256,
        requests: 256,
    }
}

fn reply(mut request: IngressRequest, expected: i64) -> Result<(), String> {
    if request.wait(Duration::from_secs(3))? != Some(RequestOutcome::Reply(expected)) {
        return Err("sparse scheduler reply/FIFO mismatch".into());
    }
    Ok(())
}

fn run(directory: &Path, count: usize, rounds: usize) -> Result<(), String> {
    if !COUNTS.contains(&count) {
        return Err("sparse probe requires 1000/10000/100000/1000000 actors".into());
    }
    let limits = || limits(count);
    let runtime = ResourceAccount::runtime(limits());
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits())?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: count,
            requests: 64,
            slice_steps: 1,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let empty_bytes = runtime.used().bytes;
    let mut pids = Vec::with_capacity(count);
    let heap_empty = global_allocator_stats().usable_bytes;
    let spawn_started = std::time::Instant::now();
    for _ in 0..count {
        pids.push(handle.spawn(
            &module,
            Resources {
                bytes: 4 << 20,
                ..limits()
            },
        )?);
    }
    let spawn_ns = spawn_started.elapsed().as_nanos() as u64;
    let populated_bytes = runtime.used().bytes;
    let heap_actor_bytes = global_allocator_stats()
        .usable_bytes
        .saturating_sub(heap_empty);
    let created_rss = sample_process_memory().map(|memory| memory.resident_bytes);
    let baseline = runtime.used();
    if handle.spawn(&module, limits()).is_ok() || runtime.used() != baseline {
        return Err("sparse scheduler full table admission mismatch".into());
    }
    let increment = module.handler("inc")?;
    let get = module.handler("get")?;
    let step = count / 100;
    for round in 0..3 {
        for start in (0..100).step_by(16) {
            let mut pending = Vec::with_capacity(32);
            for index in start..(start + 16).min(100) {
                let pid = pids[index * step];
                let delta = index as i64 + 1;
                let first =
                    handle.request(pid, &increment, &[delta], 32, Duration::from_secs(3))?;
                let second =
                    handle.request(pid, &increment, &[delta], 32, Duration::from_secs(3))?;
                pending.push((first, (2 * round + 1) * delta));
                pending.push((second, (2 * round + 2) * delta));
            }
            for (request, expected) in pending {
                reply(request, expected)?;
            }
        }
    }
    for index in 0..100 {
        let snapshot = handle.snapshot(pids[index * step])?;
        if snapshot.committed_state != Some(6 * (index as i64 + 1))
            || snapshot.last_worker.is_none()
            || snapshot.owner.is_some()
        {
            return Err("sparse scheduler state/owner/migration mismatch".into());
        }
    }
    for index in [1, count / 2 + 1, count - 1] {
        reply(
            handle.request(pids[index], &get, &[], 32, Duration::from_secs(3))?,
            0,
        )?;
    }
    let old = pids[count - 1];
    handle.stop(old)?;
    if handle
        .request(old, &get, &[], 32, Duration::from_secs(3))
        .is_ok()
    {
        return Err("sparse scheduler accepted stale Pid".into());
    }
    let replacement = handle.spawn(
        &module,
        Resources {
            bytes: 4 << 20,
            ..limits()
        },
    )?;
    if replacement == old {
        return Err("sparse scheduler reused Pid generation".into());
    }
    reply(
        handle.request(replacement, &get, &[], 32, Duration::from_secs(3))?,
        0,
    )?;
    let activated_heap = if rounds > 0 {
        pids[count - 1] = replacement;
        for _ in 0..rounds {
            for group in pids.chunks(32) {
                let mut pending = Vec::with_capacity(group.len());
                for &pid in group {
                    pending.push(handle.request(pid, &get, &[], 32, Duration::from_secs(3))?);
                }
                for mut request in pending {
                    if !matches!(
                        request.wait(Duration::from_secs(3))?,
                        Some(RequestOutcome::Reply(_))
                    ) {
                        return Err("activation probe failed".into());
                    }
                }
            }
        }
        let report = handle.drain(Duration::from_secs(3));
        if !report.drained {
            return Err(format!("activation probe drain timeout: {report:?}"));
        }
        Some(
            global_allocator_stats()
                .usable_bytes
                .saturating_sub(heap_empty)
                / count as u64,
        )
    } else {
        None
    };
    #[cfg(feature = "transfer-probe")]
    let stack_probe = stack_pool_probe_stats();
    drop((handle, scheduler, increment, get, module, tenant));
    if runtime.used() != Resources::default() {
        return Err("sparse scheduler resource leak".into());
    }
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut out = json!({"actors": count, "active": 100, "workers": 2, "replies": 600,
        "empty_bytes": empty_bytes, "populated_bytes": populated_bytes,
        "metric": "logical_reservation_not_rss", "resources_released": true,
        "heap_bytes_per_actor": heap_actor_bytes / count as u64,
        "created_rss_bytes": created_rss,
        "activation_rounds": rounds, "activated_heap_bytes_per_actor": activated_heap,
        "spawn_ns_per_actor": spawn_ns / count as u64,
        "peak_heap_bytes": global_allocator_stats().peak_usable_bytes});
    #[cfg(feature = "transfer-probe")]
    {
        out["stack_pool_probe"] = json!({
            "current_active": stack_probe.current_active,
            "peak_active": stack_probe.peak_active,
            "current_cached": stack_probe.current_cached,
            "peak_cached": stack_probe.peak_cached,
            "current_reserved_bytes": stack_probe.current_reserved_bytes,
            "peak_reserved_bytes": stack_probe.peak_reserved_bytes,
            "cache_hits": stack_probe.cache_hits,
            "fresh_allocs": stack_probe.fresh_allocs,
            "evictions": stack_probe.evictions,
            "page_reclaims": stack_probe.page_reclaims,
            "page_reclaim_bytes": stack_probe.page_reclaim_bytes,
        });
    }
    println!("{out}");
    Ok(())
}

fn capacity_probe(directory: &Path) -> Result<(), String> {
    let limit = Resources {
        bytes: 64 << 20,
        ..limits(100_000)
    };
    let runtime = ResourceAccount::runtime(limit);
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let tenant = runtime.tenant_accounted(limit)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 100_000,
            requests: 64,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let get = module.handler("get")?;
    let wake = tenant.reserve(Resources {
        bytes: 1 << 20,
        ..Resources::default()
    })?;
    let mut pids = Vec::with_capacity(100_000);
    let baseline = global_allocator_stats().usable_bytes;
    loop {
        let before = runtime.used();
        match handle.spawn(
            &module,
            Resources {
                bytes: 4 << 20,
                ..limit
            },
        ) {
            Ok(pid) => pids.push(pid),
            Err(error) if error.starts_with("resource_exhausted") => {
                if before != runtime.used() {
                    return Err("failed spawn leaked quota".into());
                }
                break;
            }
            Err(error) => return Err(error),
        }
    }
    drop(wake);
    if pids.is_empty() {
        return Err("no actors admitted".into());
    }
    let mut previous = 0;
    for percent in [0, 1, 10, 100] {
        let active = pids.len() * percent / 100;
        let mut samples = Vec::with_capacity(active - previous);
        for group in pids[previous..active].chunks(32) {
            let mut pending = Vec::with_capacity(group.len());
            for &pid in group {
                let start = std::time::Instant::now();
                pending.push((
                    start,
                    handle.request(pid, &get, &[], 32, Duration::from_secs(3))?,
                ));
            }
            for (start, request) in pending {
                reply(request, 0)?;
                samples.push(start.elapsed().as_nanos() as u64);
            }
        }
        samples.sort_unstable();
        let quantile = |permille: usize| {
            samples
                .get(samples.len().saturating_sub(1) * permille / 1000)
                .copied()
        };
        let first_p99 = quantile(990);
        let first_p999 = quantile(999);
        drop(samples);
        let stats = global_allocator_stats();
        println!(
            "{}",
            json!({"actors": pids.len(), "percent": percent, "active": active,
            "heap_per_actor": stats.usable_bytes.saturating_sub(baseline) / pids.len() as u64,
            "fragmentation_bytes": stats.fragmentation_bytes, "runtime_bytes": runtime.used().bytes,
            "rss": sample_process_memory().map(|memory| memory.resident_bytes),
            "first_p99_ns": first_p99, "first_p999_ns": first_p999})
        );
        previous = active;
    }
    drop((handle, scheduler, get, module, tenant));
    if runtime.used() != Resources::default() {
        return Err("capacity probe leaked resources".into());
    }
    Ok(())
}

fn percentile_ns(sorted: &[u64], permille: usize) -> Option<u64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = (sorted.len().saturating_sub(1) * permille) / 1000;
    Some(sorted[idx])
}

fn breakdown_probe(directory: &Path, count: usize) -> Result<(), String> {
    if !(100..=1_000_000).contains(&count) {
        return Err("breakdown count must be in 100..=1_000_000".into());
    }
    let lim = Resources {
        bytes: 1 << 40,
        processes: count as u64 + 4,
        messages: 4096,
        requests: 256,
    };
    let runtime = ResourceAccount::runtime(lim);
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let uses_heap = module.manifest().uses_heap;
    let tenant = runtime.tenant_accounted(lim)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: count + 4,
            requests: 256,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let actor_limits = Resources {
        bytes: 4 << 20,
        processes: 1,
        messages: 64,
        requests: 64,
    };
    let mut pids = Vec::with_capacity(count);
    let heap_empty = global_allocator_stats().usable_bytes;
    for _ in 0..count {
        let pid = if uses_heap {
            handle.spawn_with_heap(&module, actor_limits, 256)?
        } else {
            handle.spawn(&module, actor_limits)?
        };
        pids.push(pid);
    }

    let get_or_ping = if uses_heap {
        module.handler("ping")?
    } else {
        module.handler("get")?
    };
    let burst = if uses_heap {
        Some(module.handler("burst")?)
    } else {
        None
    };
    let clear = if uses_heap {
        Some(module.handler("clear")?)
    } else {
        None
    };

    let mut previous = 0usize;
    for percent in [0usize, 1, 10, 50, 100] {
        let active = count * percent / 100;
        if active > previous {
            for group in pids[previous..active].chunks(32) {
                if let (Some(burst_h), Some(clear_h)) = (burst.as_ref(), clear.as_ref()) {
                    let mut pending = Vec::with_capacity(group.len());
                    for &pid in group {
                        pending.push(handle.request_values(
                            pid,
                            burst_h,
                            &[
                                MessageValue::Int(1),
                                MessageValue::String("sparse-breakdown-item"),
                            ],
                            200_000,
                            Duration::from_secs(5),
                        )?);
                    }
                    for mut req in pending {
                        if !matches!(
                            req.wait(Duration::from_secs(5))?,
                            Some(RequestOutcome::Reply(_))
                        ) {
                            return Err("breakdown burst failed".into());
                        }
                    }
                    let mut pending = Vec::with_capacity(group.len());
                    for &pid in group {
                        pending.push(handle.request(
                            pid,
                            clear_h,
                            &[],
                            200_000,
                            Duration::from_secs(5),
                        )?);
                    }
                    for mut req in pending {
                        if !matches!(
                            req.wait(Duration::from_secs(5))?,
                            Some(RequestOutcome::Reply(_))
                        ) {
                            return Err("breakdown clear failed".into());
                        }
                    }
                } else {
                    let mut pending = Vec::with_capacity(group.len());
                    for &pid in group {
                        pending.push(handle.request(
                            pid,
                            &get_or_ping,
                            &[],
                            32,
                            Duration::from_secs(5),
                        )?);
                    }
                    for req in pending {
                        reply(req, 0)?;
                    }
                }
            }
            if !handle.wait_quiescent(Duration::from_secs(5)) {
                return Err(format!("breakdown quiescent timeout at {percent}%"));
            }
            for &pid in &pids[previous..active] {
                let _ = handle.trim_idle(pid)?;
            }
        }

        let alloc = global_allocator_stats();
        let heap_delta = alloc.usable_bytes.saturating_sub(heap_empty);
        let rss = sample_process_memory().map(|m| m.resident_bytes);
        #[cfg(feature = "transfer-probe")]
        let snap = handle.heap_retention_snapshot()?;

        // Measure re-wakeup latency on a bounded sample of already-activated (trimmed) actors.
        let rewake_sample_len = active.min(2048);
        let mut rewake_ns = Vec::with_capacity(rewake_sample_len);
        if let Some(raw_stride) = active.checked_div(rewake_sample_len) {
            let stride = raw_stride.max(1);
            let sample_pids: Vec<_> = (0..rewake_sample_len)
                .map(|i| pids[(i * stride) % active])
                .collect();
            for group in sample_pids.chunks(32) {
                let mut pending = Vec::with_capacity(group.len());
                for &pid in group {
                    let t0 = std::time::Instant::now();
                    pending.push((
                        t0,
                        handle.request(pid, &get_or_ping, &[], 200_000, Duration::from_secs(5))?,
                    ));
                }
                for (t0, mut req) in pending {
                    if !matches!(
                        req.wait(Duration::from_secs(5))?,
                        Some(RequestOutcome::Reply(_))
                    ) {
                        return Err("breakdown rewake failed".into());
                    }
                    rewake_ns.push(t0.elapsed().as_nanos() as u64);
                }
            }
            rewake_ns.sort_unstable();
            if !handle.wait_quiescent(Duration::from_secs(5)) {
                return Err("breakdown post-rewake quiescent timeout".into());
            }
            for &pid in &sample_pids {
                let _ = handle.trim_idle(pid)?;
            }
        }

        #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
        let mut row = json!({
            "mode": if uses_heap { "heap" } else { "scalar" },
            "probe_enabled": cfg!(feature = "transfer-probe"),
            "actors": count,
            "percent": percent,
            "activated": active,
            "heap_delta_bytes": heap_delta,
            "heap_bytes_per_actor": heap_delta as f64 / count as f64,
            "runtime_used_bytes": runtime.used().bytes,
            "os_rss_bytes": rss,
            "rewake_samples": rewake_ns.len(),
            "rewake_p50_ns": percentile_ns(&rewake_ns, 500),
            "rewake_p99_ns": percentile_ns(&rewake_ns, 990),
            "rewake_p999_ns": percentile_ns(&rewake_ns, 999),
        });
        #[cfg(feature = "transfer-probe")]
        {
            let materialized_heap_bytes = snap.materialized_table_charged_bytes
                + snap.materialized_overflow_charged_bytes
                + snap.materialized_buffer_charged_bytes
                + snap.materialized_map_charged_bytes
                + snap.materialized_spare_buffer_charged_bytes;
            let private_heap_bytes = materialized_heap_bytes + snap.dormant_retained_bytes;
            row["retention"] = json!({
                "active_mailbox_count": snap.active_mailbox_count,
                "active_mailbox_struct_bytes": snap.active_mailbox_struct_bytes,
                "live_chunk_count": snap.live_chunk_count,
                "spare_chunk_count": snap.spare_chunk_count,
                "chunk_bytes": snap.chunk_bytes,
                "prefetch_stash_count": snap.prefetch_stash_count,
                "prefetch_stash_bytes": snap.prefetch_stash_bytes,
                "template_actors": snap.template_actors,
                "materialized_actors": snap.materialized_actors,
                "dormant_actors": snap.dormant_actors,
                "shared_template_retained_bytes": snap.shared_template_retained_bytes,
                "materialized_heap_bytes": materialized_heap_bytes,
                "dormant_retained_bytes": snap.dormant_retained_bytes,
                "dormant_charged_bytes": snap.dormant_charged_bytes,
                "private_heap_bytes": private_heap_bytes,
            });
        }
        println!("{row}");
        previous = active;
    }

    drop((get_or_ping, burst, clear, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!(
            "breakdown probe leaked resources: {:?}",
            runtime.used()
        ));
    }
    Ok(())
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    if matches!(arguments.as_slice(), [flag, _, mode] if flag == "--trusted" && mode == "--capacity")
    {
        if let Err(error) = capacity_probe(Path::new(&arguments[1])) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    if matches!(arguments.as_slice(), [flag, _, mode, _] if flag == "--trusted" && mode == "--breakdown")
    {
        let count = arguments[3].parse().unwrap_or(0);
        if let Err(error) = breakdown_probe(Path::new(&arguments[1]), count) {
            eprintln!("{error}");
            std::process::exit(1);
        }
        return;
    }
    let rounds = match arguments.get(3..) {
        Some([]) => Some(0),
        Some([flag]) if flag == "--activate-all" => Some(1),
        Some([flag, count]) if flag == "--activate-all" => {
            count.parse().ok().filter(|value| (1..=100).contains(value))
        }
        _ => None,
    };
    let Some(rounds) = rounds.filter(|_| arguments[0] == "--trusted") else {
        eprintln!(
            "usage: scheduler_sparse --trusted ARTIFACT --capacity | COUNT [--activate-all [ROUNDS:1..100]]"
        );
        std::process::exit(2);
    };
    if let Err(error) = run(
        Path::new(&arguments[1]),
        arguments[2].parse().unwrap_or(0),
        rounds,
    ) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
