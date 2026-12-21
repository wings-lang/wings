//! Heap-bearing actor memory & wakeup probe.
//!
//! Measures heap delta (`WingsAllocator`), OS physical memory (`sample_process_memory`),
//! runtime quota usage, and wakeup latency across create -> burst -> drain/clear -> reactivate -> exit.
//!
//! Usage:
//!   scheduler_heap_memory --trusted ARTIFACT [ACTORS] [BURST_ITEMS]

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use wings_runtime::{
    IngressRequest, MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule,
    Scheduler, SchedulerConfig, WingsAllocator, global_allocator_stats, sample_process_memory,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

fn limits(count: usize) -> Resources {
    Resources {
        bytes: 1 << 36,
        processes: count as u64 + 4,
        messages: 65_536,
        requests: 4_096,
    }
}

fn wait_reply(mut req: IngressRequest) -> Result<i64, String> {
    match req.wait(Duration::from_secs(5))? {
        Some(RequestOutcome::Reply(v)) => Ok(v),
        other => Err(format!("unexpected reply: {other:?}")),
    }
}

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (sorted.len().saturating_sub(1) * pct) / 100;
    sorted[idx]
}

fn sample_phase(heap_empty: u64, runtime: &ResourceAccount, count: usize) -> serde_json::Value {
    let alloc = global_allocator_stats();
    let os = sample_process_memory();
    let heap_delta = alloc.usable_bytes.saturating_sub(heap_empty);
    json!({
        "heap_delta_bytes": heap_delta,
        "heap_bytes_per_actor": heap_delta / count.max(1) as u64,
        "peak_heap_bytes": alloc.peak_usable_bytes,
        "runtime_used_bytes": runtime.used().bytes,
        "os_rss_bytes": os.map(|m| m.resident_bytes),
        "os_footprint_bytes": os.map(|m| m.footprint_bytes),
    })
}

fn run(directory: &Path, count: usize, burst_items: usize) -> Result<(), String> {
    let runtime_limits = limits(count);
    let runtime = ResourceAccount::runtime(runtime_limits);
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let uses_heap = module.manifest().uses_heap;
    let tenant = runtime.tenant_accounted(runtime_limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: count + 4,
            requests: 1024,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let heap_empty = global_allocator_stats().usable_bytes;
    let mut pids = Vec::with_capacity(count);
    let actor_limits = Resources {
        bytes: 4 << 20,
        processes: 1,
        messages: 64,
        requests: 64,
    };
    for _ in 0..count {
        let pid = if uses_heap {
            handle.spawn_with_heap(&module, actor_limits, 256)?
        } else {
            handle.spawn(&module, actor_limits)?
        };
        pids.push(pid);
    }
    let created = sample_phase(heap_empty, &runtime, count);

    let mut burst_latencies = Vec::new();
    let mut reactivate_latencies = Vec::new();
    if uses_heap {
        let burst = module.handler("burst")?;
        let clear = module.handler("clear")?;
        let ping = module.handler("ping")?;

        for round in 0..burst_items {
            let label = format!("room-item-payload-{round:04}-0123456789abcdef");
            for group in pids.chunks(32) {
                let mut pending = Vec::with_capacity(group.len());
                for &pid in group {
                    let t0 = Instant::now();
                    let req = handle.request_values(
                        pid,
                        &burst,
                        &[
                            MessageValue::Int(round as i64),
                            MessageValue::String(label.as_str()),
                        ],
                        200_000,
                        Duration::from_secs(5),
                    )?;
                    pending.push((req, t0));
                }
                for (req, t0) in pending {
                    let _ = wait_reply(req)?;
                    burst_latencies.push(t0.elapsed().as_nanos() as u64);
                }
            }
        }
        let after_burst = sample_phase(heap_empty, &runtime, count);

        for group in pids.chunks(32) {
            let mut pending = Vec::with_capacity(group.len());
            for &pid in group {
                pending.push(handle.request(pid, &clear, &[], 200_000, Duration::from_secs(5))?);
            }
            for req in pending {
                let _ = wait_reply(req)?;
            }
        }
        let after_drain = sample_phase(heap_empty, &runtime, count);
        let created_delta = created["heap_delta_bytes"].as_u64().unwrap_or(0);
        let burst_delta = after_burst["heap_delta_bytes"].as_u64().unwrap_or(0);
        let drain_delta = after_drain["heap_delta_bytes"].as_u64().unwrap_or(0);
        let burst_reclaim_ratio = if burst_delta > created_delta {
            Some(
                (burst_delta.saturating_sub(drain_delta)) as f64
                    / (burst_delta - created_delta) as f64,
            )
        } else {
            None
        };

        for group in pids.chunks(32) {
            let mut pending = Vec::with_capacity(group.len());
            for &pid in group {
                let t0 = Instant::now();
                pending.push((
                    handle.request(pid, &ping, &[], 50_000, Duration::from_secs(5))?,
                    t0,
                ));
            }
            for (req, t0) in pending {
                let _ = wait_reply(req)?;
                reactivate_latencies.push(t0.elapsed().as_nanos() as u64);
            }
        }
        let after_reactivate = sample_phase(heap_empty, &runtime, count);

        burst_latencies.sort_unstable();
        reactivate_latencies.sort_unstable();
        drop((handle, scheduler, burst, clear, ping, module, tenant));
        let exited_runtime_bytes = runtime.used().bytes;
        if exited_runtime_bytes != 0 {
            return Err(format!(
                "runtime quota leak on exit: {exited_runtime_bytes} bytes"
            ));
        }
        println!(
            "{}",
            json!({
                "mode": "heap_actor",
                "actors": count,
                "burst_items": burst_items,
                "created": created,
                "after_burst": after_burst,
                "after_drain": after_drain,
                "burst_reclaim_ratio": burst_reclaim_ratio,
                "after_reactivate": after_reactivate,
                "burst_latency_ns": {
                    "p50": percentile(&burst_latencies, 50),
                    "p99": percentile(&burst_latencies, 99),
                },
                "wakeup_latency_ns": {
                    "p50": percentile(&reactivate_latencies, 50),
                    "p99": percentile(&reactivate_latencies, 99),
                },
                "exited_runtime_bytes": exited_runtime_bytes,
            })
        );
    } else {
        let inc = module.handler("inc")?;
        let get = module.handler("get")?;
        for _ in 0..burst_items {
            for group in pids.chunks(32) {
                let mut pending = Vec::with_capacity(group.len());
                for &pid in group {
                    let t0 = Instant::now();
                    pending.push((
                        handle.request(pid, &inc, &[1], 50_000, Duration::from_secs(5))?,
                        t0,
                    ));
                }
                for (req, t0) in pending {
                    let _ = wait_reply(req)?;
                    burst_latencies.push(t0.elapsed().as_nanos() as u64);
                }
            }
        }
        let after_burst = sample_phase(heap_empty, &runtime, count);

        for group in pids.chunks(32) {
            let mut pending = Vec::with_capacity(group.len());
            for &pid in group {
                let t0 = Instant::now();
                pending.push((
                    handle.request(pid, &get, &[], 50_000, Duration::from_secs(5))?,
                    t0,
                ));
            }
            for (req, t0) in pending {
                let _ = wait_reply(req)?;
                reactivate_latencies.push(t0.elapsed().as_nanos() as u64);
            }
        }
        let after_reactivate = sample_phase(heap_empty, &runtime, count);

        burst_latencies.sort_unstable();
        reactivate_latencies.sort_unstable();
        drop((handle, scheduler, inc, get, module, tenant));
        let exited_runtime_bytes = runtime.used().bytes;
        if exited_runtime_bytes != 0 {
            return Err(format!(
                "runtime quota leak on exit: {exited_runtime_bytes} bytes"
            ));
        }
        println!(
            "{}",
            json!({
                "mode": "scalar_control",
                "actors": count,
                "burst_items": burst_items,
                "created": created,
                "after_burst": after_burst,
                "after_reactivate": after_reactivate,
                "burst_latency_ns": {
                    "p50": percentile(&burst_latencies, 50),
                    "p99": percentile(&burst_latencies, 99),
                },
                "wakeup_latency_ns": {
                    "p50": percentile(&reactivate_latencies, 50),
                    "p99": percentile(&reactivate_latencies, 99),
                },
                "exited_runtime_bytes": exited_runtime_bytes,
            })
        );
    }
    Ok(())
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() < 2 || args[0] != "--trusted" {
        eprintln!("usage: scheduler_heap_memory --trusted ARTIFACT [ACTORS] [BURST_ITEMS]");
        std::process::exit(2);
    }
    let count = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1_000);
    let burst = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(8);
    if let Err(err) = run(Path::new(&args[1]), count, burst) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
