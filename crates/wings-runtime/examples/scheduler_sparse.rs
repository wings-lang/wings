use std::path::Path;
use std::time::Duration;

use serde_json::json;
#[cfg(feature = "transfer-probe")]
use wings_runtime::stack_pool_probe_stats;
use wings_runtime::{
    IngressRequest, RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler,
    SchedulerConfig, WingsAllocator, global_allocator_stats, sample_process_memory,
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
            Err(error) if wings_runtime::RuntimeError::is_backpressure(&error) => {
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
