//! Heap-bearing actor memory & wakeup probe.
//!
//! Measures heap delta (`WingsAllocator`), OS physical memory (`sample_process_memory`),
//! runtime quota usage, and wakeup latency across create -> burst -> drain/clear -> reactivate -> exit.
//!
//! Usage:
//!   scheduler_heap_memory --trusted ARTIFACT [ACTORS] [BURST_ITEMS] [CYCLES]

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
use wings_runtime::{
    IngressRequest, MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule,
    Scheduler, SchedulerConfig, SchedulerHandle, WingsAllocator, global_allocator_stats,
    sample_process_memory,
};
#[cfg(feature = "transfer-probe")]
use wings_runtime::{
    SPARE_BUFFER_BUCKET_LABELS, SPARE_BUFFER_BUCKETS, SpareBufferProbeStats,
    spare_buffer_probe_stats,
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

#[cfg(feature = "transfer-probe")]
fn retention_json(handle: &SchedulerHandle) -> Result<serde_json::Value, String> {
    let snap = handle.heap_retention_snapshot()?;
    Ok(json!({
        "live_actors": snap.live_actors,
        "no_heap_actors": snap.no_heap_actors,
        "template_actors": snap.template_actors,
        "materialized_actors": snap.materialized_actors,
        "dormant_actors": snap.dormant_actors,
        "in_flight_actors": snap.in_flight_actors,
        "shared_template_retained_bytes": snap.shared_template_retained_bytes,
        "materialized_table_charged_bytes": snap.materialized_table_charged_bytes,
        "materialized_overflow_charged_bytes": snap.materialized_overflow_charged_bytes,
        "materialized_buffer_charged_bytes": snap.materialized_buffer_charged_bytes,
        "materialized_map_charged_bytes": snap.materialized_map_charged_bytes,
        "materialized_spare_buffer_charged_bytes": snap.materialized_spare_buffer_charged_bytes,
        "materialized_spare_buffer_count": snap.materialized_spare_buffer_count,
        "materialized_overflow_free_entries": snap.materialized_overflow_free_entries,
        "materialized_overflow_free_entry_bytes": snap.materialized_overflow_free_entry_bytes,
        "materialized_overflow_live_width_waste_bytes": snap.materialized_overflow_live_width_waste_bytes,
        "dormant_retained_bytes": snap.dormant_retained_bytes,
        "dormant_charged_bytes": snap.dormant_charged_bytes,
    }))
}

#[cfg(feature = "transfer-probe")]
fn spare_probe_json(delta: SpareBufferProbeStats) -> serde_json::Value {
    let mut buckets = serde_json::Map::new();
    for i in 0..SPARE_BUFFER_BUCKETS {
        let attempts = delta.take_attempts[i];
        let hits = delta.take_hits[i];
        if attempts == 0
            && hits == 0
            && delta.push_count[i] == 0
            && delta.evict_count[i] == 0
            && delta.drain_count[i] == 0
        {
            continue;
        }
        let hit_rate = if attempts > 0 {
            Some(hits as f64 / attempts as f64)
        } else {
            None
        };
        buckets.insert(
            SPARE_BUFFER_BUCKET_LABELS[i].to_string(),
            json!({
                "take_attempts": attempts,
                "take_hits": hits,
                "hit_rate": hit_rate,
                "push_count": delta.push_count[i],
                "evict_count": delta.evict_count[i],
                "drain_count": delta.drain_count[i],
                "drain_bytes": delta.drain_bytes[i],
            }),
        );
    }
    serde_json::Value::Object(buckets)
}

fn gc_pause_json(handle: &SchedulerHandle) -> serde_json::Value {
    let hist = handle.metrics().latencies.gc_pause;
    json!({
        "count": hist.count,
        "p50_upper_ns": hist.quantile_upper_ns(0.50),
        "p95_upper_ns": hist.quantile_upper_ns(0.95),
        "p99_upper_ns": hist.quantile_upper_ns(0.99),
        "max_ns": if hist.count > 0 { Some(hist.max_ns) } else { None },
    })
}

fn sample_phase(
    heap_empty: u64,
    runtime: &ResourceAccount,
    count: usize,
    handle: &SchedulerHandle,
) -> Result<serde_json::Value, String> {
    let alloc = global_allocator_stats();
    let os = sample_process_memory();
    let heap_delta = alloc.usable_bytes.saturating_sub(heap_empty);
    let frag_ratio = if alloc.usable_bytes > 0 {
        Some(
            ((alloc.fragmentation_bytes as f64 / alloc.usable_bytes as f64) * 10000.0).round()
                / 10000.0,
        )
    } else {
        None
    };
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut value = json!({
        "heap_delta_bytes": heap_delta,
        "heap_bytes_per_actor": heap_delta / count.max(1) as u64,
        "peak_heap_bytes": alloc.peak_usable_bytes,
        "allocator_requested_bytes": alloc.requested_bytes,
        "allocator_usable_bytes": alloc.usable_bytes,
        "allocator_fragmentation_bytes": alloc.fragmentation_bytes,
        "allocator_fragmentation_ratio": frag_ratio,
        "runtime_used_bytes": runtime.used().bytes,
        "os_rss_bytes": os.map(|m| m.resident_bytes),
        "os_footprint_bytes": os.map(|m| m.footprint_bytes),
        "gc_pause": gc_pause_json(handle),
    });
    #[cfg(feature = "transfer-probe")]
    {
        value["total_allocations"] = json!(alloc.total_allocations);
        value["total_allocated_bytes"] = json!(alloc.total_allocated_bytes);
        value["heap_retention"] = retention_json(handle)?;
    }
    #[cfg(not(feature = "transfer-probe"))]
    let _ = handle;
    Ok(value)
}

fn run(directory: &Path, count: usize, burst_items: usize, cycles: usize) -> Result<(), String> {
    let runtime_limits = limits(count);
    let runtime = ResourceAccount::runtime(runtime_limits);
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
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
    let created = sample_phase(heap_empty, &runtime, count, &handle)?;

    if uses_heap {
        let burst = module.handler("burst")?;
        let clear = module.handler("clear")?;
        let ping = module.handler("ping")?;
        let created_delta = created["heap_delta_bytes"].as_u64().unwrap_or(0);
        let mut cycle_reports = Vec::with_capacity(cycles);
        let mut last_after_burst = serde_json::Value::Null;
        let mut last_after_drain = serde_json::Value::Null;
        let mut last_after_reactivate = serde_json::Value::Null;
        let mut last_reclaim_ratio = None;
        let mut last_burst_p50 = 0u64;
        let mut last_burst_p99 = 0u64;
        let mut last_wakeup_p50 = 0u64;
        let mut last_wakeup_p99 = 0u64;

        for cycle in 0..cycles {
            #[cfg(feature = "transfer-probe")]
            let alloc_cycle_start = global_allocator_stats();
            #[cfg(feature = "transfer-probe")]
            let spare_before = spare_buffer_probe_stats();
            let mut burst_latencies = Vec::new();
            let mut reactivate_latencies = Vec::new();

            for round in 0..burst_items {
                let label = format!("room-item-payload-{cycle:02}-{round:04}-0123456789abcdef");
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
            let after_burst = sample_phase(heap_empty, &runtime, count, &handle)?;
            #[cfg(feature = "transfer-probe")]
            let alloc_after_burst = global_allocator_stats();

            for group in pids.chunks(32) {
                let mut pending = Vec::with_capacity(group.len());
                for &pid in group {
                    pending.push(handle.request(
                        pid,
                        &clear,
                        &[],
                        200_000,
                        Duration::from_secs(5),
                    )?);
                }
                for req in pending {
                    let _ = wait_reply(req)?;
                }
            }
            let after_drain = sample_phase(heap_empty, &runtime, count, &handle)?;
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

            let mut trimmed_idle = 0usize;
            for &pid in &pids {
                if handle.trim_idle(pid)? {
                    trimmed_idle += 1;
                }
            }
            let after_idle = sample_phase(heap_empty, &runtime, count, &handle)?;
            #[cfg(feature = "transfer-probe")]
            let alloc_before_reactivate = global_allocator_stats();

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
            let after_reactivate = sample_phase(heap_empty, &runtime, count, &handle)?;
            #[cfg(feature = "transfer-probe")]
            let alloc_after_reactivate = global_allocator_stats();
            #[cfg(feature = "transfer-probe")]
            let spare_delta = spare_buffer_probe_stats().delta_since(spare_before);

            burst_latencies.sort_unstable();
            reactivate_latencies.sort_unstable();
            last_burst_p50 = percentile(&burst_latencies, 50);
            last_burst_p99 = percentile(&burst_latencies, 99);
            last_wakeup_p50 = percentile(&reactivate_latencies, 50);
            last_wakeup_p99 = percentile(&reactivate_latencies, 99);
            last_after_burst = after_burst.clone();
            last_after_drain = after_drain.clone();
            last_after_reactivate = after_reactivate.clone();
            last_reclaim_ratio = burst_reclaim_ratio;

            #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
            let mut report = json!({
                "cycle": cycle,
                "after_burst": after_burst,
                "after_drain": after_drain,
                "trimmed_idle": trimmed_idle,
                "after_idle": after_idle,
                "after_reactivate": after_reactivate,
                "burst_reclaim_ratio": burst_reclaim_ratio,
                "burst_latency_ns": {
                    "p50": last_burst_p50,
                    "p99": last_burst_p99,
                },
                "wakeup_latency_ns": {
                    "p50": last_wakeup_p50,
                    "p99": last_wakeup_p99,
                },
            });
            #[cfg(feature = "transfer-probe")]
            {
                report["burst_allocations"] = json!(
                    alloc_after_burst
                        .total_allocations
                        .saturating_sub(alloc_cycle_start.total_allocations)
                );
                report["burst_allocated_bytes"] = json!(
                    alloc_after_burst
                        .total_allocated_bytes
                        .saturating_sub(alloc_cycle_start.total_allocated_bytes)
                );
                report["reactivate_allocations"] = json!(
                    alloc_after_reactivate
                        .total_allocations
                        .saturating_sub(alloc_before_reactivate.total_allocations)
                );
                report["reactivate_allocated_bytes"] = json!(
                    alloc_after_reactivate
                        .total_allocated_bytes
                        .saturating_sub(alloc_before_reactivate.total_allocated_bytes)
                );
                report["spare_buffer_probe"] = spare_probe_json(spare_delta);
            }
            cycle_reports.push(report);
        }

        drop((handle, scheduler, burst, clear, ping, module, tenant));
        let exited_runtime_bytes = runtime.used().bytes;
        if exited_runtime_bytes != 0 {
            return Err(format!(
                "runtime quota leak on exit: {exited_runtime_bytes} bytes"
            ));
        }
        let mut out = json!({
            "mode": "heap_actor",
            "actors": count,
            "burst_items": burst_items,
            "cycles_count": cycles,
            "created": created,
            "after_burst": last_after_burst,
            "after_drain": last_after_drain,
            "burst_reclaim_ratio": last_reclaim_ratio,
            "after_reactivate": last_after_reactivate,
            "burst_latency_ns": {
                "p50": last_burst_p50,
                "p99": last_burst_p99,
            },
            "wakeup_latency_ns": {
                "p50": last_wakeup_p50,
                "p99": last_wakeup_p99,
            },
            "exited_runtime_bytes": exited_runtime_bytes,
        });
        if cycles > 1 || cfg!(feature = "transfer-probe") {
            out["cycles"] = serde_json::Value::Array(cycle_reports);
        }
        println!("{out}");
    } else {
        let mut burst_latencies = Vec::new();
        let mut reactivate_latencies = Vec::new();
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
        let after_burst = sample_phase(heap_empty, &runtime, count, &handle)?;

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
        let after_reactivate = sample_phase(heap_empty, &runtime, count, &handle)?;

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
        eprintln!(
            "usage: scheduler_heap_memory --trusted ARTIFACT [ACTORS] [BURST_ITEMS] [CYCLES]"
        );
        std::process::exit(2);
    }
    let count = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(1_000);
    let burst = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(8);
    let cycles = args.get(4).and_then(|s| s.parse().ok()).unwrap_or(1).max(1);
    if let Err(err) = run(Path::new(&args[1]), count, burst, cycles) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
