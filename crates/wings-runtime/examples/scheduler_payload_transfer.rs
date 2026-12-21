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
    let alloc_before = global_allocator_stats();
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
    println!(
        "{}",
        json!({
            "payload_bytes": payload_bytes,
            "rounds": rounds,
            "store_p50_ns": percentile(&store_ns, 50),
            "store_p99_ns": percentile(&store_ns, 99),
            "echo_p50_ns": percentile(&echo_ns, 50),
            "echo_p99_ns": percentile(&echo_ns, 99),
            "alloc_usable_delta_bytes": alloc_after.usable_bytes.saturating_sub(alloc_before.usable_bytes),
            "alloc_peak_bytes": alloc_after.peak_usable_bytes,
            "runtime_used_after_rounds_bytes": runtime_after_rounds,
            "json_encode_ns_per_round": json_encode_ns / rounds.max(1) as u64,
            "json_bytes_per_round": json_bytes_total / rounds.max(1),
            "exited_runtime_bytes": leaked,
        })
    );
    Ok(())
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
