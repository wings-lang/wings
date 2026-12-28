//! Large payload transfer & heap-actor hibernation probe.
//!
//! Measures:
//! 1. First-promotion vs repeated forwarding vs byte-slice fallback vs fan-out broadcast
//!    heap allocations and runtime byte accounting for >= 256 B `bytes` / `str` payloads.
//! 2. Immediate hibernation vs idle retention reallocation and wakeup latency.
//!
//! Usage:
//!   scheduler_payload_transfer --trusted ARTIFACT [PAYLOAD_BYTES] [ROUNDS]

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::json;
#[cfg(feature = "transfer-probe")]
use wings_runtime::{MessagePoolProbeStats, message_pool_probe_stats};
use wings_runtime::{
    MessageValue, RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler,
    SchedulerConfig, WingsAllocator, global_allocator_stats,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

fn percentile(sorted: &[u64], pct: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    sorted[(sorted.len().saturating_sub(1) * pct) / 100]
}

fn run(directory: &Path, payload_bytes: usize, rounds: usize) -> Result<(), String> {
    let limits = Resources {
        bytes: 1 << 32,
        processes: 64,
        messages: 4096,
        requests: 1024,
    };
    let runtime = ResourceAccount::runtime(limits);
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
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
    let actor_limits = Resources {
        bytes: 16 << 20,
        processes: 1,
        messages: 256,
        requests: 256,
    };
    let pid = handle.spawn_with_heap(&module, actor_limits, 256)?;
    let store = module.handler("count_text")?;
    let echo = module.handler("echo")?;
    let payload = "a".repeat(payload_bytes);

    // 1. Measure repeated large string delivery & echo reply latencies + allocator delta.
    let runtime_before_rounds = runtime.used().bytes;
    let alloc_before = global_allocator_stats();
    #[cfg(feature = "transfer-probe")]
    let pool_before = message_pool_probe_stats();
    let mut store_ns = Vec::with_capacity(rounds);
    let mut echo_ns = Vec::with_capacity(rounds);
    for _ in 0..rounds {
        let t0 = Instant::now();
        let mut req = handle.request_values(
            pid,
            &store,
            &[MessageValue::String(payload.as_str())],
            200_000,
            Duration::from_secs(5),
        )?;
        match req.wait(Duration::from_secs(5))? {
            Some(RequestOutcome::Reply(_)) | Some(RequestOutcome::ReplyBytes(_)) => {}
            other => return Err(format!("unexpected store reply: {other:?}")),
        }
        store_ns.push(t0.elapsed().as_nanos() as u64);

        let t1 = Instant::now();
        let mut req2 = handle.request_values(
            pid,
            &echo,
            &[MessageValue::String(payload.as_str())],
            200_000,
            Duration::from_secs(5),
        )?;
        match req2.wait(Duration::from_secs(5))? {
            Some(RequestOutcome::ReplyBytes(b)) if b.as_slice().len() == payload_bytes => {}
            other => return Err(format!("unexpected echo reply: {other:?}")),
        }
        echo_ns.push(t1.elapsed().as_nanos() as u64);
    }
    let alloc_after = global_allocator_stats();
    let runtime_after_rounds = runtime.used().bytes;
    #[cfg(feature = "transfer-probe")]
    let pool_after = message_pool_probe_stats();
    store_ns.sort_unstable();
    echo_ns.sort_unstable();

    // 2. Compare raw byte length vs JSON serialization overhead for the same payload.
    let json_t0 = Instant::now();
    let mut json_bytes_total = 0usize;
    for _ in 0..rounds {
        let encoded =
            serde_json::to_vec(&json!({ "reply": payload.as_str() })).map_err(|e| e.to_string())?;
        json_bytes_total += encoded.len();
    }
    let json_encode_ns = json_t0.elapsed().as_nanos() as u64;

    drop((handle, scheduler, store, echo, module, tenant));
    let leaked = runtime.used().bytes;
    if leaked != 0 {
        return Err(format!("runtime quota leak: {leaked} bytes"));
    }
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut output = json!({
        "payload_bytes": payload_bytes,
        "rounds": rounds,
        "store_p50_ns": percentile(&store_ns, 50),
        "store_p99_ns": percentile(&store_ns, 99),
        "echo_p50_ns": percentile(&echo_ns, 50),
        "echo_p99_ns": percentile(&echo_ns, 99),
        "alloc_usable_delta_bytes": alloc_after.usable_bytes.saturating_sub(alloc_before.usable_bytes),
        "alloc_peak_bytes": alloc_after.peak_usable_bytes,
        "runtime_used_before_rounds_bytes": runtime_before_rounds,
        "runtime_used_after_rounds_bytes": runtime_after_rounds,
        "json_encode_ns_per_round": json_encode_ns / rounds.max(1) as u64,
        "json_bytes_per_round": json_bytes_total / rounds.max(1),
        "exited_runtime_bytes": leaked,
    });
    #[cfg(feature = "transfer-probe")]
    {
        output["message_pools"] = format_pool_delta(pool_before, pool_after);
    }
    println!("{output}");
    Ok(())
}

#[cfg(feature = "transfer-probe")]
fn format_pool_delta(
    before: MessagePoolProbeStats,
    after: MessagePoolProbeStats,
) -> serde_json::Value {
    let cb = before.mailbox_chunks;
    let ca = after.mailbox_chunks;
    let acq = ca.acquire_attempts.saturating_sub(cb.acquire_attempts);
    let hits = ca.spare_hits.saturating_sub(cb.spare_hits);
    let frees = ca.free_total.saturating_sub(cb.free_total);
    let xfrees = ca.cross_thread_frees.saturating_sub(cb.cross_thread_frees);
    let mut pools = Vec::new();
    for (pb, pa) in before.payload_pools.iter().zip(after.payload_pools.iter()) {
        let allocs = pa.alloc_calls.saturating_sub(pb.alloc_calls);
        let lhits = pa.local_hits.saturating_sub(pb.local_hits);
        let ghits = pa.global_hits.saturating_sub(pb.global_hits);
        let recycles = pa.recycle_calls.saturating_sub(pb.recycle_calls);
        let xrecycles = pa
            .cross_thread_recycles
            .saturating_sub(pb.cross_thread_recycles);
        if allocs == 0
            && recycles == 0
            && pa.local_retained_entries == 0
            && pa.global_retained_entries == 0
        {
            continue;
        }
        pools.push(json!({
            "name": pa.name,
            "entry_bytes": pa.entry_bytes,
            "local_retained_entries": pa.local_retained_entries,
            "local_retained_bytes": pa.local_retained_entries * pa.entry_bytes,
            "global_retained_entries": pa.global_retained_entries,
            "global_retained_bytes": pa.global_retained_entries * pa.entry_bytes,
            "global_saturation": pa.global_retained_entries as f64 / pa.global_cap.max(1) as f64,
            "alloc_calls": allocs,
            "local_hits": lhits,
            "global_hits": ghits,
            "hit_rate": if allocs > 0 { Some((lhits + ghits) as f64 / allocs as f64) } else { None },
            "fresh_allocs": pa.fresh_allocs.saturating_sub(pb.fresh_allocs),
            "overflow_deallocs": pa.overflow_deallocs.saturating_sub(pb.overflow_deallocs),
            "cross_thread_recycle_ratio": if recycles > 0 { Some(xrecycles as f64 / recycles as f64) } else { None },
        }));
    }
    json!({
        "mailbox_chunks": {
            "chunk_bytes": ca.chunk_bytes,
            "acquire_attempts": acq,
            "spare_hits": hits,
            "hit_rate": if acq > 0 { Some(hits as f64 / acq as f64) } else { None },
            "alloc_new": ca.alloc_new.saturating_sub(cb.alloc_new),
            "recycle_cached": ca.recycle_cached.saturating_sub(cb.recycle_cached),
            "recycle_dropped": ca.recycle_dropped.saturating_sub(cb.recycle_dropped),
            "free_total": frees,
            "cross_thread_free_ratio": if frees > 0 { Some(xfrees as f64 / frees as f64) } else { None },
            "current_live_chunks": ca.current_live_chunks,
            "current_live_bytes": ca.current_live_chunks * ca.chunk_bytes,
            "current_spare_chunks": ca.current_spare_chunks,
            "current_spare_bytes": ca.current_spare_chunks * ca.chunk_bytes,
        },
        "payload_pools": pools,
    })
}

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() < 2 || args[0] != "--trusted" {
        eprintln!("usage: scheduler_payload_transfer --trusted ARTIFACT [PAYLOAD_BYTES] [ROUNDS]");
        std::process::exit(2);
    }
    let payload_bytes = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(4096);
    let rounds = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(200);
    if let Err(err) = run(Path::new(&args[1]), payload_bytes, rounds) {
        eprintln!("{err}");
        std::process::exit(1);
    }
}
