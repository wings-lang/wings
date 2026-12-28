//! Map first-write & reference key/value cost probe (P0).
//!
//! Compares 1, 8, and 1,000 updates per message across:
//!   - `int_int`: scalar `map<int, int>`
//!   - `str_int`: string-keyed `map<str, int>` (pre-allocated keys)
//!   - `int_pair`: reference record values `map<int, Pair>` (constructs Pair per update)
//!   - `int_str`: reference string values `map<int, str>` (pre-allocated values)
//!
//! Build with `--features wings-compiler/transfer-probe,wings-runtime/transfer-probe`
//! for allocation and map root-rebuild counters, and without `transfer-probe` for timing.

use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(feature = "transfer-probe")]
use wings_runtime::{HeapSlotProbeStats, MapProbeStats, heap_slot_probe_stats, map_probe_stats};
use wings_runtime::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    WingsAllocator, global_allocator_stats,
};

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

#[cfg(feature = "transfer-probe")]
#[derive(Clone, Copy)]
struct MapDelta {
    set_count: u64,
    inplace_success: u64,
    inplace_committed: u64,
    inplace_unsupported: u64,
    inplace_copied_nodes: u64,
    root_rebuild: u64,
    node_bytes: u64,
    root_bytes: u64,
}

#[cfg(feature = "transfer-probe")]
impl MapDelta {
    fn between(before: MapProbeStats, after: MapProbeStats) -> Self {
        Self {
            set_count: after.map_set_count.saturating_sub(before.map_set_count),
            inplace_success: after
                .map_inplace_success_count
                .saturating_sub(before.map_inplace_success_count),
            inplace_committed: after
                .map_inplace_committed_count
                .saturating_sub(before.map_inplace_committed_count),
            inplace_unsupported: after
                .map_inplace_unsupported_count
                .saturating_sub(before.map_inplace_unsupported_count),
            inplace_copied_nodes: after
                .map_inplace_copied_node_count
                .saturating_sub(before.map_inplace_copied_node_count),
            root_rebuild: after
                .map_root_rebuild_count
                .saturating_sub(before.map_root_rebuild_count),
            node_bytes: after
                .map_node_allocated_bytes
                .saturating_sub(before.map_node_allocated_bytes),
            root_bytes: after
                .map_root_allocated_bytes
                .saturating_sub(before.map_root_allocated_bytes),
        }
    }
}

#[cfg(feature = "transfer-probe")]
fn slot_gc_delta(before: HeapSlotProbeStats, after: HeapSlotProbeStats) -> (u64, u64, u64) {
    let minor = after.gc_minor_count.saturating_sub(before.gc_minor_count);
    let full = after.gc_full_count.saturating_sub(before.gc_full_count);
    (minor + full, minor, full)
}

struct Case {
    label: &'static str,
    handler: &'static str,
    verify_kind: i64,
}

const CASES: [Case; 4] = [
    Case {
        label: "int_int",
        handler: "update_int",
        verify_kind: 0,
    },
    Case {
        label: "str_int",
        handler: "update_str_key",
        verify_kind: 1,
    },
    Case {
        label: "int_pair",
        handler: "update_pair_val",
        verify_kind: 2,
    },
    Case {
        label: "int_str",
        handler: "update_str_val",
        verify_kind: 3,
    },
];

fn measure_case(
    directory: &Path,
    case: &Case,
    updates_per_msg: i64,
    messages: i64,
) -> Result<(), String> {
    let limits = Resources {
        bytes: 256 << 20,
        processes: 16,
        messages: 256,
        requests: 32,
    };
    let runtime = ResourceAccount::runtime(limits);
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            capacity: 16,
            workers: 1,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let actor = handle.spawn_with_heap(
        &module,
        Resources {
            bytes: 64 << 20,
            ..limits
        },
        1024,
    )?;
    let timeout = Duration::from_secs(10);
    let request = |handler: &wings_runtime::HandlerId, args: &[i64]| -> Result<i64, String> {
        let mut pending = handle.request(actor, handler, args, 50_000_000, timeout)?;
        match pending.wait(timeout)? {
            Some(RequestOutcome::Reply(v)) => Ok(v),
            other => Err(format!(
                "unexpected reply: {other:?}; faults: {:?}",
                handle.recent_faults()
            )),
        }
    };
    let setup = module.handler("setup")?;
    let update = module.handler(case.handler)?;
    let verify = module.handler("verify")?;

    if request(&setup, &[128])? != 128 {
        return Err("setup did not populate 128 entries".into());
    }
    // Warmup one message so initial heap/storage structures are live.
    if request(&update, &[updates_per_msg])? != updates_per_msg {
        return Err("warmup update mismatch".into());
    }

    let gc_before = handle.metrics().latencies.gc_pause.count;
    let alloc_before = global_allocator_stats();
    #[cfg(feature = "transfer-probe")]
    let map_before = map_probe_stats();
    #[cfg(feature = "transfer-probe")]
    let slot_before = heap_slot_probe_stats();
    let cpu_before = cpu_ns()?;
    let wall_before = Instant::now();

    for _ in 0..messages {
        if request(&update, &[updates_per_msg])? != updates_per_msg {
            return Err("update reply mismatch".into());
        }
    }

    let elapsed_ns = wall_before.elapsed().as_nanos() as u64;
    let cpu_elapsed_ns = cpu_ns()? - cpu_before;
    let alloc_after = global_allocator_stats();
    let gc_after = handle.metrics().latencies.gc_pause.count;
    #[cfg(feature = "transfer-probe")]
    let map_delta = MapDelta::between(map_before, map_probe_stats());
    #[cfg(feature = "transfer-probe")]
    let (slot_gc, slot_gc_minor, slot_gc_full) =
        slot_gc_delta(slot_before, heap_slot_probe_stats());

    if request(&verify, &[case.verify_kind])? != 128 {
        return Err("map length changed unexpectedly".into());
    }
    drop((setup, update, verify, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!("runtime leak: {:?}", runtime.used()));
    }

    let total_updates = (messages * updates_per_msg) as f64;
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut out = serde_json::json!({
        "case": case.label,
        "probe_enabled": cfg!(feature = "transfer-probe"),
        "updates_per_msg": updates_per_msg,
        "messages": messages,
        "total_updates": messages * updates_per_msg,
        "wall_ns_per_update": elapsed_ns as f64 / total_updates,
        "cpu_ns_per_update": cpu_elapsed_ns as f64 / total_updates,
        "gc_count": gc_after.saturating_sub(gc_before),
        "runtime_exit_bytes": runtime.used().bytes,
    });
    #[cfg(feature = "transfer-probe")]
    {
        let allocs = alloc_after
            .total_allocations
            .saturating_sub(alloc_before.total_allocations);
        let bytes = alloc_after
            .total_allocated_bytes
            .saturating_sub(alloc_before.total_allocated_bytes);
        out["allocations_per_update"] = serde_json::json!(allocs as f64 / total_updates);
        out["allocated_bytes_per_update"] = serde_json::json!(bytes as f64 / total_updates);
        out["map_set_count"] = serde_json::json!(map_delta.set_count);
        out["map_root_rebuild_count"] = serde_json::json!(map_delta.root_rebuild);
        out["map_root_rebuild_per_msg"] =
            serde_json::json!(map_delta.root_rebuild as f64 / messages as f64);
        out["map_root_rebuild_ratio"] = serde_json::json!(if map_delta.set_count > 0 {
            map_delta.root_rebuild as f64 / map_delta.set_count as f64
        } else {
            0.0
        });
        out["map_inplace_success_count"] = serde_json::json!(map_delta.inplace_success);
        out["map_inplace_success_ratio"] = serde_json::json!(if map_delta.set_count > 0 {
            map_delta.inplace_success as f64 / map_delta.set_count as f64
        } else {
            0.0
        });
        out["map_inplace_committed_count"] = serde_json::json!(map_delta.inplace_committed);
        out["map_inplace_unsupported_count"] = serde_json::json!(map_delta.inplace_unsupported);
        out["map_inplace_copied_node_count"] = serde_json::json!(map_delta.inplace_copied_nodes);
        out["map_node_bytes_per_update"] =
            serde_json::json!(map_delta.node_bytes as f64 / total_updates);
        out["map_root_bytes_per_update"] =
            serde_json::json!(map_delta.root_bytes as f64 / total_updates);
        out["slot_gc_count"] = serde_json::json!(slot_gc);
        out["slot_gc_minor_count"] = serde_json::json!(slot_gc_minor);
        out["slot_gc_full_count"] = serde_json::json!(slot_gc_full);
    }
    #[cfg(not(feature = "transfer-probe"))]
    {
        let _ = (alloc_before, alloc_after);
    }
    println!("{out}");
    Ok(())
}

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.len() != 2 || args[0] != "--trusted" {
        return Err("usage: scheduler_map_first_write --trusted ARTIFACT".into());
    }
    let directory = Path::new(&args[1]);
    let configs = [(1i64, 1000i64), (8, 250), (1000, 32)];
    for case in &CASES {
        for &(updates_per_msg, messages) in &configs {
            measure_case(directory, case, updates_per_msg, messages)?;
        }
    }
    Ok(())
}
