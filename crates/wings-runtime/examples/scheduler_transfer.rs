#![recursion_limit = "256"]

use std::time::{Duration, Instant};

use wings_runtime::SLOT_PROBE_LAYOUT_BUCKETS;
#[cfg(feature = "transfer-probe")]
use wings_runtime::{
    HeapSlotProbeStats, MapProbeStats, heap_slot_probe_stats, map_probe_stats,
    slot_probe_layout_label,
};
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
    if unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut clock) } != 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(clock.tv_sec as u64 * 1_000_000_000 + clock.tv_nsec as u64)
}

struct Measurement {
    cpu_ns_per_op: f64,
    allocations_per_op: Option<f64>,
    allocated_bytes_per_op: Option<f64>,
    local_digest: i64,
}

#[derive(Clone, Copy, Default)]
struct MapProbeDelta {
    set_count: u64,
    inplace_success: u64,
    inplace_full_success: u64,
    inplace_partial_success: u64,
    inplace_reused_ancestors: u64,
    inplace_copied_nodes: u64,
    inplace_partial_fallback: u64,
    root_rebuild: u64,
    branch_entries: u64,
    branch_children: u64,
    node_bytes: u64,
    root_bytes: u64,
    inplace_not_requested: u64,
    inplace_committed: u64,
    inplace_slot_shared: u64,
    inplace_root_shared: u64,
    inplace_child_shared: u64,
    inplace_missing_key: u64,
    inplace_unsupported: u64,
    inplace_shared_depth: [u64; 16],
}

#[cfg(feature = "transfer-probe")]
impl MapProbeDelta {
    fn between(before: MapProbeStats, after: MapProbeStats) -> Self {
        Self {
            set_count: after.map_set_count.saturating_sub(before.map_set_count),
            inplace_success: after
                .map_inplace_success_count
                .saturating_sub(before.map_inplace_success_count),
            inplace_full_success: after
                .map_inplace_full_success_count
                .saturating_sub(before.map_inplace_full_success_count),
            inplace_partial_success: after
                .map_inplace_partial_success_count
                .saturating_sub(before.map_inplace_partial_success_count),
            inplace_reused_ancestors: after
                .map_inplace_reused_ancestor_count
                .saturating_sub(before.map_inplace_reused_ancestor_count),
            inplace_copied_nodes: after
                .map_inplace_copied_node_count
                .saturating_sub(before.map_inplace_copied_node_count),
            inplace_partial_fallback: after
                .map_inplace_partial_fallback_count
                .saturating_sub(before.map_inplace_partial_fallback_count),
            root_rebuild: after
                .map_root_rebuild_count
                .saturating_sub(before.map_root_rebuild_count),
            branch_entries: after
                .map_branch_entry_count
                .saturating_sub(before.map_branch_entry_count),
            branch_children: after
                .map_branch_child_count
                .saturating_sub(before.map_branch_child_count),
            node_bytes: after
                .map_node_allocated_bytes
                .saturating_sub(before.map_node_allocated_bytes),
            root_bytes: after
                .map_root_allocated_bytes
                .saturating_sub(before.map_root_allocated_bytes),
            inplace_not_requested: after
                .map_inplace_not_requested_count
                .saturating_sub(before.map_inplace_not_requested_count),
            inplace_committed: after
                .map_inplace_committed_count
                .saturating_sub(before.map_inplace_committed_count),
            inplace_slot_shared: after
                .map_inplace_slot_shared_count
                .saturating_sub(before.map_inplace_slot_shared_count),
            inplace_root_shared: after
                .map_inplace_root_shared_count
                .saturating_sub(before.map_inplace_root_shared_count),
            inplace_child_shared: after
                .map_inplace_child_shared_count
                .saturating_sub(before.map_inplace_child_shared_count),
            inplace_missing_key: after
                .map_inplace_missing_key_count
                .saturating_sub(before.map_inplace_missing_key_count),
            inplace_unsupported: after
                .map_inplace_unsupported_count
                .saturating_sub(before.map_inplace_unsupported_count),
            inplace_shared_depth: std::array::from_fn(|index| {
                after.map_inplace_shared_depth[index]
                    .saturating_sub(before.map_inplace_shared_depth[index])
            }),
        }
    }
}

#[cfg_attr(not(feature = "transfer-probe"), allow(dead_code))]
#[derive(Clone, Copy)]
struct SlotProbeDelta {
    inline_new_slots: u64,
    slow_new_slots: u64,
    inplace_reuse_slots: u64,
    new_slots_by_layout: [u64; SLOT_PROBE_LAYOUT_BUCKETS],
    gc_minor_count: u64,
    gc_full_count: u64,
    gc_live_before_slots: u64,
    gc_live_after_slots: u64,
    gc_reclaimed_slots: u64,
}

#[cfg(feature = "transfer-probe")]
impl SlotProbeDelta {
    fn between(before: HeapSlotProbeStats, after: HeapSlotProbeStats) -> Self {
        Self {
            inline_new_slots: after
                .inline_new_slots
                .saturating_sub(before.inline_new_slots),
            slow_new_slots: after.slow_new_slots.saturating_sub(before.slow_new_slots),
            inplace_reuse_slots: after
                .inplace_reuse_slots
                .saturating_sub(before.inplace_reuse_slots),
            new_slots_by_layout: std::array::from_fn(|index| {
                after.new_slots_by_layout[index].saturating_sub(before.new_slots_by_layout[index])
            }),
            gc_minor_count: after.gc_minor_count.saturating_sub(before.gc_minor_count),
            gc_full_count: after.gc_full_count.saturating_sub(before.gc_full_count),
            gc_live_before_slots: after
                .gc_live_before_slots
                .saturating_sub(before.gc_live_before_slots),
            gc_live_after_slots: after
                .gc_live_after_slots
                .saturating_sub(before.gc_live_after_slots),
            gc_reclaimed_slots: after
                .gc_reclaimed_slots
                .saturating_sub(before.gc_reclaimed_slots),
        }
    }
}

fn measure(
    directory: &std::path::Path,
    width: i64,
    kind: i64,
    size: i64,
    rounds: i64,
    control: Option<&Measurement>,
) -> Result<Measurement, String> {
    let limits = Resources {
        bytes: 512 << 20,
        processes: 1024,
        messages: 4096,
        requests: 32,
    };
    let runtime = ResourceAccount::runtime(limits);
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            capacity: 1024,
            workers: 2,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let root = handle.spawn_with_heap(
        &module,
        Resources {
            bytes: 128 << 20,
            ..limits
        },
        256,
    )?;
    let timeout = Duration::from_secs(10);
    let request = |handler: &wings_runtime::HandlerId, args: &[i64]| {
        let mut pending = handle.request(root, handler, args, 50_000_000, timeout)?;
        match pending.wait(timeout)? {
            Some(RequestOutcome::Reply(value)) => Ok(value),
            outcome => Err(format!(
                "unexpected response: {outcome:?}; faults: {:?}",
                handle.recent_faults()
            )),
        }
    };
    let burst = module.handler("burst")?;
    let total = module.handler("total")?;
    if request(&module.handler("setup")?, &[width, kind, size])? != width {
        return Err("wrong target count".into());
    }
    let per_round = if width == 0 { 1000 } else { width };
    let mut host_polls = 0u64;
    let mut run_round = |round: i64, count_polls: bool| -> Result<(), String> {
        if request(&burst, &[kind])? != per_round {
            return Err("incomplete dispatch".into());
        }
        let expected = round * per_round * size;
        let deadline = Instant::now() + timeout;
        loop {
            if count_polls {
                host_polls += 1;
            }
            let acknowledged = request(&total, &[])?;
            if acknowledged == expected {
                return Ok(());
            }
            if acknowledged > expected || Instant::now() >= deadline {
                return Err(format!(
                    "expected {expected}, got {acknowledged}; {:?}",
                    handle.recent_faults()
                ));
            }
            std::thread::yield_now();
        }
    };
    run_round(1, false)?;
    let previous = handle.metrics().latencies.gc_pause;
    let before = global_allocator_stats();
    #[cfg(feature = "transfer-probe")]
    let map_before = map_probe_stats();
    #[cfg(feature = "transfer-probe")]
    let slot_before = heap_slot_probe_stats();
    let cpu_start = cpu_ns()?;
    let start = Instant::now();
    for round in 2..=rounds + 1 {
        run_round(round, true)?;
    }
    let elapsed = start.elapsed();
    let cpu = cpu_ns()? - cpu_start;
    let after = global_allocator_stats();
    #[cfg(feature = "transfer-probe")]
    let map_delta = Some(MapProbeDelta::between(map_before, map_probe_stats()));
    #[cfg(not(feature = "transfer-probe"))]
    let map_delta: Option<MapProbeDelta> = None;
    let operations = rounds * if width == 1 { 2 } else { per_round };
    #[cfg(feature = "transfer-probe")]
    let slot_delta = Some(SlotProbeDelta::between(
        slot_before,
        heap_slot_probe_stats(),
    ));
    #[cfg(not(feature = "transfer-probe"))]
    let slot_delta: Option<SlotProbeDelta> = None;
    #[cfg(feature = "transfer-probe")]
    let slot_new_by_layout_per_op: Option<serde_json::Map<String, serde_json::Value>> = slot_delta
        .map(|delta| {
            let records = &module.manifest().records;
            let mut output = serde_json::Map::new();
            for (bucket, &count) in delta.new_slots_by_layout.iter().enumerate() {
                if count != 0 {
                    let label = slot_probe_layout_label(bucket, records);
                    output.insert(label, serde_json::json!(count as f64 / operations as f64));
                }
            }
            output
        });
    #[cfg(not(feature = "transfer-probe"))]
    let slot_new_by_layout_per_op: Option<serde_json::Map<String, serde_json::Value>> = None;
    let mut pauses = handle.metrics().latencies.gc_pause;
    for (bucket, base) in pauses.buckets.iter_mut().zip(previous.buckets) {
        *bucket -= base;
    }
    pauses.count = pauses.buckets.iter().sum();
    let used = runtime.used().bytes;
    let local_digest = request(&module.handler("local_digest")?, &[])?;
    let expected = request(&module.handler("clear")?, &[])?;
    std::thread::sleep(Duration::from_millis(20));
    let idle = global_allocator_stats();
    let idle_used = runtime.used().bytes;
    let wake = Instant::now();
    if request(&total, &[])? != expected {
        return Err("wrong total on wakeup".into());
    }
    let wake_ns = wake.elapsed().as_nanos();
    drop((burst, total, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!("resources retained: {:?}", runtime.used()));
    }
    let average = |count: u64| count as f64 / operations as f64;
    let cpu_ns_per_op = average(cpu);
    #[cfg(feature = "transfer-probe")]
    let counters = [
        Some(average(after.total_allocations - before.total_allocations)),
        Some(average(
            after.total_allocated_bytes - before.total_allocated_bytes,
        )),
        Some(average(
            after.payload_copy_bytes - before.payload_copy_bytes,
        )),
    ];
    #[cfg(not(feature = "transfer-probe"))]
    let counters = [None::<f64>; 3];
    let payload_cpu_ns_per_op = control.map(|base| (cpu_ns_per_op - base.cpu_ns_per_op).max(0.0));
    let payload_allocations_per_op =
        control.and_then(|base| Some((counters[0]? - base.allocations_per_op?).max(0.0)));
    let payload_allocated_bytes_per_op =
        control.and_then(|base| Some((counters[1]? - base.allocated_bytes_per_op?).max(0.0)));
    let heap_drop_bytes = after.usable_bytes.saturating_sub(idle.usable_bytes);
    let heap_drop_ratio = if after.usable_bytes > 0 {
        heap_drop_bytes as f64 / after.usable_bytes as f64
    } else {
        0.0
    };
    let runtime_drop_bytes = used.saturating_sub(idle_used);
    let map_set_count = map_delta.map(|delta| delta.set_count);
    let map_inplace_success = map_delta.map(|delta| delta.inplace_success);
    let map_inplace_full_success = map_delta.map(|delta| delta.inplace_full_success);
    let map_inplace_partial_success = map_delta.map(|delta| delta.inplace_partial_success);
    let map_inplace_reused_ancestors = map_delta.map(|delta| delta.inplace_reused_ancestors);
    let map_inplace_copied_nodes = map_delta.map(|delta| delta.inplace_copied_nodes);
    let map_inplace_partial_fallback = map_delta.map(|delta| delta.inplace_partial_fallback);
    let map_root_rebuild = map_delta.map(|delta| delta.root_rebuild);
    let map_branch_entries = map_delta.map(|delta| delta.branch_entries);
    let map_branch_children = map_delta.map(|delta| delta.branch_children);
    let map_node_bytes = map_delta.map(|delta| delta.node_bytes);
    let map_root_bytes = map_delta.map(|delta| delta.root_bytes);
    let map_inplace_not_requested = map_delta.map(|delta| delta.inplace_not_requested);
    let map_inplace_committed = map_delta.map(|delta| delta.inplace_committed);
    let map_inplace_slot_shared = map_delta.map(|delta| delta.inplace_slot_shared);
    let map_inplace_root_shared = map_delta.map(|delta| delta.inplace_root_shared);
    let map_inplace_child_shared = map_delta.map(|delta| delta.inplace_child_shared);
    let map_inplace_missing_key = map_delta.map(|delta| delta.inplace_missing_key);
    let map_inplace_unsupported = map_delta.map(|delta| delta.inplace_unsupported);
    let map_inplace_shared_depth = map_delta.map(|delta| delta.inplace_shared_depth);
    let ratio = |num: Option<u64>, den: Option<u64>| match (num, den) {
        (Some(num), Some(den)) if den > 0 => Some(num as f64 / den as f64),
        _ => None,
    };
    let slot_per_op = |count: Option<u64>| count.map(|count| count as f64 / operations as f64);
    let slot_inline_new_per_op = slot_per_op(slot_delta.map(|delta| delta.inline_new_slots));
    let slot_slow_new_per_op = slot_per_op(slot_delta.map(|delta| delta.slow_new_slots));
    let slot_inplace_reuse_per_op = slot_per_op(slot_delta.map(|delta| delta.inplace_reuse_slots));
    let slot_gc_count = slot_delta.map(|delta| delta.gc_minor_count + delta.gc_full_count);
    let slot_gc_minor_count = slot_delta.map(|delta| delta.gc_minor_count);
    let slot_gc_full_count = slot_delta.map(|delta| delta.gc_full_count);
    let slot_gc_live_before_slots = slot_delta.map(|delta| delta.gc_live_before_slots);
    let slot_gc_live_after_slots = slot_delta.map(|delta| delta.gc_live_after_slots);
    let slot_gc_reclaimed_slots = slot_delta.map(|delta| delta.gc_reclaimed_slots);
    let slot_gc_live_before_avg = match (slot_gc_live_before_slots, slot_gc_count) {
        (Some(total), Some(count)) if count > 0 => Some(total as f64 / count as f64),
        _ => None,
    };
    let slot_gc_live_after_avg = match (slot_gc_live_after_slots, slot_gc_count) {
        (Some(total), Some(count)) if count > 0 => Some(total as f64 / count as f64),
        _ => None,
    };
    println!(
        "{}",
        serde_json::json!({
            "topology": match width { 0 => "local", 1 => "chain", _ => "fanout" },
            "targets": width,
            "kind": (["bytes", "str", "int_list", "json", "map", "scalar_control", "map_snapshot", "map_single_key", "map_same_bucket", "map_random", "map_same_bucket_match", "list_query_sum", "list_prebuilt_query_sum", "local_control"][kind as usize]),
            "size": size, "rounds": rounds, "operations": operations,
            "local_digest": local_digest,
            "host_polls": host_polls,
            "elapsed_ns": elapsed.as_nanos(), "cpu_ns_per_op": cpu_ns_per_op,
            "payload_cpu_ns_per_op": payload_cpu_ns_per_op,
            "allocations_per_op": counters[0],
            "payload_allocations_per_op": payload_allocations_per_op,
            "allocated_bytes_per_op": counters[1],
            "payload_allocated_bytes_per_op": payload_allocated_bytes_per_op,
            "payload_copy_bytes_per_op": counters[2],
            "map_set_count": map_set_count,
            "map_inplace_success_count": map_inplace_success,
            "map_inplace_success_ratio": ratio(map_inplace_success, map_set_count),
            "map_inplace_full_success_count": map_inplace_full_success,
            "map_inplace_partial_success_count": map_inplace_partial_success,
            "map_inplace_reused_ancestor_count": map_inplace_reused_ancestors,
            "map_inplace_copied_node_count": map_inplace_copied_nodes,
            "map_inplace_partial_fallback_count": map_inplace_partial_fallback,
            "map_inplace_not_requested_count": map_inplace_not_requested,
            "map_inplace_committed_count": map_inplace_committed,
            "map_inplace_slot_shared_count": map_inplace_slot_shared,
            "map_inplace_root_shared_count": map_inplace_root_shared,
            "map_inplace_child_shared_count": map_inplace_child_shared,
            "map_inplace_missing_key_count": map_inplace_missing_key,
            "map_inplace_unsupported_count": map_inplace_unsupported,
            "map_inplace_shared_depth": map_inplace_shared_depth,
            "map_root_rebuild_count": map_root_rebuild,
            "map_root_rebuild_ratio": ratio(map_root_rebuild, map_set_count),
            "map_branch_entry_count": map_branch_entries,
            "map_branch_child_count": map_branch_children,
            "map_node_allocated_bytes": map_node_bytes,
            "map_root_allocated_bytes": map_root_bytes,
            "map_root_allocated_ratio": ratio(map_root_bytes, map_node_bytes),
            "gc_count": pauses.count, "gc_p99_upper_ns": pauses.quantile_upper_ns(0.99),
            "slot_inline_new_per_op": slot_inline_new_per_op,
            "slot_slow_new_per_op": slot_slow_new_per_op,
            "slot_inplace_reuse_per_op": slot_inplace_reuse_per_op,
            "slot_new_by_layout_per_op": slot_new_by_layout_per_op,
            "slot_gc_count": slot_gc_count,
            "slot_gc_minor_count": slot_gc_minor_count,
            "slot_gc_full_count": slot_gc_full_count,
            "slot_gc_live_before_slots": slot_gc_live_before_slots,
            "slot_gc_live_after_slots": slot_gc_live_after_slots,
            "slot_gc_live_before_avg": slot_gc_live_before_avg,
            "slot_gc_live_after_avg": slot_gc_live_after_avg,
            "slot_gc_reclaimed_slots": slot_gc_reclaimed_slots,
            "heap_before_bytes": before.usable_bytes, "heap_after_bytes": after.usable_bytes,
            "heap_idle_bytes": idle.usable_bytes, "heap_drop_bytes": heap_drop_bytes,
            "heap_drop_ratio": heap_drop_ratio,
            "runtime_after_bytes": used, "runtime_idle_bytes": idle_used, "runtime_drop_bytes": runtime_drop_bytes,
            "wake_ns": wake_ns, "runtime_exit_bytes": runtime.used().bytes,
        })
    );
    Ok(Measurement {
        cpu_ns_per_op,
        allocations_per_op: counters[0],
        allocated_bytes_per_op: counters[1],
        local_digest,
    })
}

fn same_bucket_digest(rounds: i64) -> i64 {
    let keys = [7i64, 16, 21, 37, 46, 56, 60, 69, 93, 94, 101, 110, 119];
    let mut digest = keys.len() as i64 * 1_000_000_007;
    for (index, &key) in keys.iter().enumerate() {
        // index % 13 == index; the last visit in a 1,000-step round is
        // 988 + index for 0..=11 and 987 for 12.
        let last = if index < 12 { 988 + index as i64 } else { 987 };
        let value = rounds * 1000 + last;
        digest += key * 1_000_003 + value;
    }
    digest
}

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if !(2..=3).contains(&args.len()) || args[0] != "--trusted" {
        return Err("usage: scheduler_transfer --trusted ARTIFACT [ROUNDS]".into());
    }
    let rounds = args
        .get(2)
        .map_or("8", String::as_str)
        .parse::<i64>()
        .ok()
        .filter(|count| (1..=1000).contains(count))
        .ok_or("rounds must be 1..1000")?;
    let directory = std::path::Path::new(&args[1]);
    for width in [1, 100, 1000] {
        let control = measure(directory, width, 5, 1, rounds, None)?;
        for kind in [0, 1] {
            for size in [256, 4096, 65536] {
                measure(directory, width, kind, size, rounds, Some(&control))?;
            }
        }
        measure(directory, width, 2, 32, rounds, Some(&control))?;
        measure(directory, width, 3, 10, rounds, Some(&control))?;
        measure(directory, width, 3, 32770, rounds, Some(&control))?;
    }
    measure(directory, 0, 4, 1, rounds, None)?;
    measure(directory, 0, 6, 1, rounds, None)?;
    let expected = same_bucket_digest(rounds);
    let mut same_bucket_digest: Option<i64> = None;
    for kind in [7, 8, 9, 10, 11, 12, 13] {
        let measurement = measure(directory, 0, kind, 1, rounds, None)?;
        if matches!(kind, 8 | 10) {
            if measurement.local_digest != expected {
                return Err(format!(
                    "kind {kind} map digest {} != expected {expected}",
                    measurement.local_digest
                ));
            }
            if let Some(previous) = same_bucket_digest {
                if previous != measurement.local_digest {
                    return Err(format!(
                        "same-bucket map digests differ: {previous} vs {}",
                        measurement.local_digest
                    ));
                }
            } else {
                same_bucket_digest = Some(measurement.local_digest);
            }
        } else if matches!(kind, 11 | 12 | 13) && measurement.local_digest != 0 {
            return Err(format!(
                "kind {kind} unexpectedly mutated local map: {}",
                measurement.local_digest
            ));
        }
    }
    Ok(())
}
