//! Calibrated kernel hotspot profiler for:
//! 1. Mailbox lifecycle memory, re-wake p99, and multi-producer throughput across
//!    never-woken, burst-then-idle, and hot-active actor cohorts.
//! 2. RequestHub::retire_actor exit latency under controlled internal Actor-to-Actor
//!    `ask` pressure (0 / 256 / 2048 pending), separating unrelated actor exit,
//!    request caller exit, and request target exit, plus an external `get` negative control.

use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use wings_runtime::{
    HandlerId, RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler,
    SchedulerConfig, SchedulerHandle, SchedulerPid, WingsAllocator, global_allocator_stats,
    sample_process_memory,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

const ACTIVATION_BATCH: usize = 32;
const ACTIVATION_ROUNDS: usize = 1;
const RETIRE_TABLE_CAPACITY: usize = 4096;
const RETIRE_ACTOR_CAPACITY: usize = 4096;
const RETIRE_WORKERS: usize = 2;

fn percentile(values: &mut [u64], pct: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let idx = (((values.len() - 1) as f64) * pct).round() as usize;
    values[idx.min(values.len() - 1)]
}

fn wait_reply_int(
    handle: &SchedulerHandle,
    pid: SchedulerPid,
    handler: &HandlerId,
    args: &[i64],
    timeout: Duration,
) -> Result<i64, String> {
    let mut req = handle
        .request(pid, handler, args, 1 << 20, timeout)
        .map_err(|e| e.to_string())?;
    match req.wait(timeout).map_err(|e| e.to_string())? {
        Some(RequestOutcome::Reply(v)) => Ok(v),
        other => Err(format!(
            "unexpected int reply: {other:?}; faults={:?}",
            handle.recent_faults()
        )),
    }
}

fn wait_reply_pid(
    handle: &SchedulerHandle,
    pid: SchedulerPid,
    handler: &HandlerId,
    timeout: Duration,
) -> Result<SchedulerPid, String> {
    let mut req = handle
        .request(pid, handler, &[], 1 << 20, timeout)
        .map_err(|e| e.to_string())?;
    match req.wait(timeout).map_err(|e| e.to_string())? {
        Some(RequestOutcome::Reply(cap)) => pid
            .decode_peer(cap)
            .ok_or_else(|| "failed to decode peer pid".into()),
        other => Err(format!("unexpected pid reply: {other:?}")),
    }
}

fn profile_mailbox_cohorts(
    module_dir: &Path,
    count: usize,
    activation_rounds: usize,
) -> Result<serde_json::Value, String> {
    let limits = Resources {
        bytes: 1 << 38,
        processes: count as u64 + 16,
        messages: 4096,
        requests: 4096,
    };
    let runtime = ResourceAccount::runtime(limits);
    let _runtime_baseline = runtime.used();
    // SAFETY: `module_dir` is a trusted Wings profiling artifact passed on the
    // CLI and remains unchanged while loaded into `runtime`.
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

    // Align with scheduler_sparse: allocate the PID Vec BEFORE capturing heap baseline.
    let mut pids = Vec::with_capacity(count);
    let before_alloc = global_allocator_stats();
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

    // Cohort B: burst-then-idle with unified batch size (32) and round count.
    let burst_start = Instant::now();
    for round in 0..activation_rounds {
        let expected = (round + 1) as i64;
        for chunk in pids.chunks(ACTIVATION_BATCH) {
            let mut reqs = Vec::with_capacity(chunk.len());
            for &pid in chunk {
                reqs.push(
                    handle
                        .request(pid, &inc, &[1], 256, Duration::from_secs(5))
                        .map_err(|e| e.to_string())?,
                );
            }
            for mut req in reqs {
                if req
                    .wait(Duration::from_secs(5))
                    .map_err(|e| e.to_string())?
                    != Some(RequestOutcome::Reply(expected))
                {
                    return Err("unexpected burst reply".into());
                }
            }
        }
    }
    let burst_ms = burst_start.elapsed().as_secs_f64() * 1000.0;
    if !handle.wait_quiescent(Duration::from_secs(5)) {
        return Err("mailbox cohort wait_quiescent returned false; discarding sample".into());
    }
    let idle_after_burst_alloc = global_allocator_stats();
    let idle_after_burst_rss = sample_process_memory().map(|m| m.resident_bytes);

    // Re-wake latency on a sampled subset of dormant-after-burst actors.
    let sample_n = count.min(256);
    let mut rewake_ns = Vec::with_capacity(sample_n);
    for &pid in pids.iter().take(sample_n) {
        let t0 = Instant::now();
        let val = wait_reply_int(&handle, pid, &get, &[], Duration::from_secs(5))?;
        if val != activation_rounds as i64 {
            return Err(format!("unexpected rewake reply: {val}"));
        }
        rewake_ns.push(t0.elapsed().as_nanos() as u64);
    }

    // Single-producer serial latency on hot subset.
    let hot_n = count.min(16);
    let hot_rounds = 200usize;
    let hot_start = Instant::now();
    let mut hot_ns = Vec::with_capacity(hot_n * hot_rounds);
    for round in 0..hot_rounds {
        for &pid in pids.iter().take(hot_n) {
            let t0 = Instant::now();
            let val = wait_reply_int(&handle, pid, &inc, &[1], Duration::from_secs(5))?;
            let expected = (activation_rounds + round + 1) as i64;
            if val != expected {
                return Err(format!("unexpected serial hot reply: {val} != {expected}"));
            }
            hot_ns.push(t0.elapsed().as_nanos() as u64);
        }
    }
    let hot_elapsed = hot_start.elapsed().as_secs_f64();

    // Multi-producer concurrent delivery stress test (4 threads -> hot subset).
    let producer_threads = 4usize;
    let ops_per_producer = 500usize;
    let hot_pids = Arc::new(pids.iter().copied().take(hot_n).collect::<Vec<_>>());
    let mp_start = Instant::now();
    let mut joins = Vec::with_capacity(producer_threads);
    for tid in 0..producer_threads {
        let h = handle.clone();
        let target_pids = Arc::clone(&hot_pids);
        let inc_h = inc.clone();
        joins.push(thread::spawn(move || -> Result<Vec<u64>, String> {
            let mut lats = Vec::with_capacity(ops_per_producer);
            for i in 0..ops_per_producer {
                let pid = target_pids[(tid + i) % target_pids.len()];
                let t0 = Instant::now();
                let _ = wait_reply_int(&h, pid, &inc_h, &[1], Duration::from_secs(5))?;
                lats.push(t0.elapsed().as_nanos() as u64);
            }
            Ok(lats)
        }));
    }
    let mut mp_ns = Vec::with_capacity(producer_threads * ops_per_producer);
    for j in joins {
        let sub = j
            .join()
            .map_err(|_| "multi-producer thread panicked".to_owned())??;
        mp_ns.extend(sub);
    }
    let mp_elapsed = mp_start.elapsed().as_secs_f64();
    if !handle.wait_quiescent(Duration::from_secs(5)) {
        return Err("post multi-producer wait_quiescent returned false; discarding sample".into());
    }
    let hot_alloc = global_allocator_stats();

    let cold_delta = cold_alloc
        .usable_bytes
        .saturating_sub(before_alloc.usable_bytes);
    let idle_delta = idle_after_burst_alloc
        .usable_bytes
        .saturating_sub(before_alloc.usable_bytes);

    Ok(json!({
        "actors": count,
        "activation_rounds": activation_rounds,
        "activation_batch": ACTIVATION_BATCH,
        "memory_attribution": "global_heap_delta_includes_scheduler_and_actor_overhead_not_only_active_mailbox",
        "never_woken_bytes_per_actor": (cold_delta as f64) / (count as f64),
        "burst_then_idle_bytes_per_actor": (idle_delta as f64) / (count as f64),
        "retained_control_delta_bytes_per_actor": (idle_delta.saturating_sub(cold_delta) as f64) / (count as f64),
        "cold_rss_bytes": cold_rss,
        "idle_after_burst_rss_bytes": idle_after_burst_rss,
        "burst_wake_ms": (burst_ms * 100.0).round() / 100.0,
        "rewake_p50_ns": percentile(&mut rewake_ns, 0.50),
        "rewake_p99_ns": percentile(&mut rewake_ns, 0.99),
        "serial_hot_p99_ns": percentile(&mut hot_ns, 0.99),
        "serial_hot_ops_per_sec": ((hot_n * hot_rounds) as f64 / hot_elapsed.max(1e-6)).round(),
        "multi_producer_threads": producer_threads,
        "multi_producer_ops": mp_ns.len(),
        "multi_producer_p50_ns": percentile(&mut mp_ns, 0.50),
        "multi_producer_p99_ns": percentile(&mut mp_ns, 0.99),
        "multi_producer_ops_per_sec": (mp_ns.len() as f64 / mp_elapsed.max(1e-6)).round(),
        "hot_usable_bytes": hot_alloc.usable_bytes,
    }))
}

fn wait_until<F: Fn() -> bool>(timeout: Duration, cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::yield_now();
    }
    cond()
}

struct StopTiming {
    stop_return_ns: u64,
    exit_confirmed_ns: u64,
    resource_refund_ns: u64,
}

fn measure_stop(
    handle: &SchedulerHandle,
    tenant: &ResourceAccount,
    pid: SchedulerPid,
    expected_processes_after: u64,
    expected_requests_after: usize,
) -> Result<StopTiming, String> {
    let t0 = Instant::now();
    handle.stop(pid)?;
    let stop_return_ns = t0.elapsed().as_nanos() as u64;
    if !wait_until(Duration::from_secs(5), || handle.snapshot(pid).is_err()) {
        return Err("actor exit was not confirmed within 5s".into());
    }
    let exit_confirmed_ns = t0.elapsed().as_nanos() as u64;
    if !wait_until(Duration::from_secs(5), || {
        tenant.used().processes <= expected_processes_after
            && handle.metrics().requests_active <= expected_requests_after
    }) {
        return Err(format!(
            "resource refund not observed within 5s: procs={} (exp <= {}), reqs={} (exp <= {})",
            tenant.used().processes,
            expected_processes_after,
            handle.metrics().requests_active,
            expected_requests_after
        ));
    }
    let resource_refund_ns = t0.elapsed().as_nanos() as u64;
    Ok(StopTiming {
        stop_return_ns,
        exit_confirmed_ns,
        resource_refund_ns,
    })
}

fn setup_internal_asks(
    handle: &SchedulerHandle,
    caller_mod: &ScalarModule,
    limits: Resources,
    pending: usize,
) -> Result<(SchedulerPid, SchedulerPid), String> {
    let init = caller_mod.handler("init")?;
    let fire = caller_mod.handler("fire")?;
    let caller = handle.spawn_with_heap(caller_mod, limits, 1024)?;
    let holder = wait_reply_pid(handle, caller, &init, Duration::from_secs(5))?;
    if pending > 0 {
        let baseline_active = handle.metrics().requests_active;
        let sent = wait_reply_int(
            handle,
            caller,
            &fire,
            &[pending as i64, 30_000],
            Duration::from_secs(5),
        )?;
        if sent as usize != pending {
            return Err(format!("caller fired {sent} != expected {pending}"));
        }
        if !wait_until(Duration::from_secs(5), || {
            handle
                .metrics()
                .requests_active
                .saturating_sub(baseline_active)
                >= pending
        }) {
            return Err(format!(
                "requests_active delta did not reach {pending}: got {}",
                handle
                    .metrics()
                    .requests_active
                    .saturating_sub(baseline_active)
            ));
        }
    }
    Ok((caller, holder))
}

fn profile_retire_scaling(
    counter_dir: &Path,
    retire_bundle_dir: &Path,
    pending_counts: &[usize],
    exits_per_level: usize,
) -> Result<serde_json::Value, String> {
    let limits = Resources {
        bytes: 1 << 36,
        processes: RETIRE_ACTOR_CAPACITY as u64,
        messages: 16_384,
        requests: RETIRE_TABLE_CAPACITY as u64,
    };
    let runtime = ResourceAccount::runtime(limits);
    let runtime_baseline = runtime.used();
    // SAFETY: `retire_bundle_dir` is a trusted Wings multi-actor bundle passed
    // on the CLI and remains unchanged while loaded into `runtime`.
    let (modules, _entry_idx) =
        unsafe { ScalarModule::load_bundle_accounted(retire_bundle_dir, &runtime) }?;
    // SAFETY: `counter_dir` is a trusted Wings artifact passed on the CLI and
    // remains unchanged while loaded into `runtime`.
    let counter_mod = unsafe { ScalarModule::load_accounted(counter_dir, &runtime) }?;
    let caller_mod = modules
        .iter()
        .find(|m| m.manifest().process == "Caller")
        .ok_or("retire-probe bundle missing Caller")?
        .clone();
    let holder_mod = modules
        .iter()
        .find(|m| m.manifest().process == "Holder")
        .ok_or("retire-probe bundle missing Holder")?
        .clone();
    let victim_mod = modules
        .iter()
        .find(|m| m.manifest().process == "Victim")
        .ok_or("retire-probe bundle missing Victim")?
        .clone();

    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: RETIRE_WORKERS,
            capacity: RETIRE_ACTOR_CAPACITY,
            requests: RETIRE_TABLE_CAPACITY,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    handle.register_modules(&modules)?;
    handle.set_actor_policy(
        &holder_mod,
        wings_runtime::ActorSpawnPolicy {
            heap_records: Some(1024),
            limits: Some(limits),
            outbound_tcp_policy: None,
        },
    )?;

    let caller_done = caller_mod.handler("done")?;
    let counter_get = counter_mod.handler("get")?;

    // Negative control: external `get` occupies ReplyTable, NOT RequestHub (`requests_active`).
    let neg_actor = handle.spawn(&counter_mod, limits)?;
    let neg_req = handle
        .request(neg_actor, &counter_get, &[], 256, Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    let neg_requests_active = handle.metrics().requests_active;
    let mut neg_req = neg_req;
    let _ = neg_req
        .wait(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    drop(neg_req);
    handle.stop(neg_actor)?;
    if !wait_until(Duration::from_secs(5), || tenant.used().processes == 0) {
        return Err("negative control actor did not release".into());
    }

    let baseline_used = tenant.used();
    let mut rows = Vec::new();

    for &pending in pending_counts {
        // 1. Unrelated actor exits while `pending` internal asks are active.
        let (caller, holder) = setup_internal_asks(&handle, &caller_mod, limits, pending)?;
        let active_before = handle.metrics().requests_active;
        if active_before != pending {
            return Err(format!(
                "invalid sample: requests_active before unrelated exits is {active_before}, expected {pending}"
            ));
        }

        let mut victims = Vec::with_capacity(exits_per_level);
        for _ in 0..exits_per_level {
            victims.push(handle.spawn(&victim_mod, limits)?);
        }
        let probe_before = handle.retire_probe_stats();
        let mut stop_ret_ns = Vec::with_capacity(exits_per_level);
        let mut exit_conf_ns = Vec::with_capacity(exits_per_level);
        let mut refund_ns = Vec::with_capacity(exits_per_level);
        let mut remaining_procs = tenant.used().processes;
        for pid in victims {
            remaining_procs -= 1;
            let timing = measure_stop(&handle, &tenant, pid, remaining_procs, pending)?;
            stop_ret_ns.push(timing.stop_return_ns);
            exit_conf_ns.push(timing.exit_confirmed_ns);
            refund_ns.push(timing.resource_refund_ns);
        }
        let probe_after = handle.retire_probe_stats();
        let active_after = handle.metrics().requests_active;
        if active_after != pending {
            return Err(format!(
                "invalid sample: requests_active dropped during timing ({active_before} -> {active_after}); premature timeout"
            ));
        }

        // Stop holder first to release all deferred replies cleanly, then stop caller.
        handle.stop(holder)?;
        if pending > 0
            && !wait_until(Duration::from_secs(5), || {
                wait_reply_int(&handle, caller, &caller_done, &[], Duration::from_secs(5))
                    .is_ok_and(|d| d as usize == pending)
            })
        {
            return Err("caller did not observe all released completions".into());
        }
        handle.stop(caller)?;
        if !handle.wait_quiescent(Duration::from_secs(5))
            || !wait_until(Duration::from_secs(5), || {
                let u = tenant.used();
                u.processes == 0
                    && u.messages == 0
                    && u.requests == 0
                    && handle.metrics().requests_active == 0
            })
        {
            return Err(format!(
                "unrelated scenario did not return to baseline: used={:?}, baseline={:?}, metrics_reqs={}",
                tenant.used(),
                baseline_used,
                handle.metrics().requests_active
            ));
        }

        // 2. Caller (request owner) exit with `pending` active internal asks.
        let caller_exit_row = if pending > 0 {
            let (c, h) = setup_internal_asks(&handle, &caller_mod, limits, pending)?;
            let p0 = handle.retire_probe_stats();
            let timing = measure_stop(&handle, &tenant, c, baseline_used.processes + 1, 0)?;
            let p1 = handle.retire_probe_stats();
            handle.stop(h)?;
            if !handle.wait_quiescent(Duration::from_secs(5))
                || !wait_until(Duration::from_secs(5), || {
                    let u = tenant.used();
                    u.processes == 0
                        && u.messages == 0
                        && u.requests == 0
                        && handle.metrics().requests_active == 0
                })
            {
                return Err("caller_exit scenario did not return to baseline".into());
            }
            json!({
                "stop_return_ns": timing.stop_return_ns,
                "exit_confirmed_ns": timing.exit_confirmed_ns,
                "resource_refund_ns": timing.resource_refund_ns,
                "slots_visited": p1.slots_visited.saturating_sub(p0.slots_visited),
                "lock_wait_ns": p1.lock_wait_ns.saturating_sub(p0.lock_wait_ns),
            })
        } else {
            serde_json::Value::Null
        };

        // 3. Target (holder) exit with `pending` active internal asks.
        let target_exit_row = if pending > 0 {
            let (c, h) = setup_internal_asks(&handle, &caller_mod, limits, pending)?;
            let p0 = handle.retire_probe_stats();
            let timing = measure_stop(&handle, &tenant, h, baseline_used.processes + 1, 0)?;
            let p1 = handle.retire_probe_stats();
            if !wait_until(Duration::from_secs(5), || {
                wait_reply_int(&handle, c, &caller_done, &[], Duration::from_secs(5))
                    .is_ok_and(|d| d as usize == pending)
            }) {
                return Err("caller did not receive failure completions after target exit".into());
            }
            handle.stop(c)?;
            if !handle.wait_quiescent(Duration::from_secs(5))
                || !wait_until(Duration::from_secs(5), || {
                    let u = tenant.used();
                    u.processes == 0
                        && u.messages == 0
                        && u.requests == 0
                        && handle.metrics().requests_active == 0
                })
            {
                return Err("target_exit scenario did not return to baseline".into());
            }
            json!({
                "stop_return_ns": timing.stop_return_ns,
                "exit_confirmed_ns": timing.exit_confirmed_ns,
                "resource_refund_ns": timing.resource_refund_ns,
                "slots_visited": p1.slots_visited.saturating_sub(p0.slots_visited),
                "lock_wait_ns": p1.lock_wait_ns.saturating_sub(p0.lock_wait_ns),
            })
        } else {
            serde_json::Value::Null
        };

        rows.push(json!({
            "pending_internal_asks": pending,
            "requests_active_before": active_before,
            "requests_active_after": active_after,
            "unrelated_exits": {
                "exits": exits_per_level,
                "stop_return_p50_ns": percentile(&mut stop_ret_ns, 0.50),
                "stop_return_p99_ns": percentile(&mut stop_ret_ns, 0.99),
                "exit_confirmed_p50_ns": percentile(&mut exit_conf_ns, 0.50),
                "exit_confirmed_p99_ns": percentile(&mut exit_conf_ns, 0.99),
                "resource_refund_p50_ns": percentile(&mut refund_ns, 0.50),
                "resource_refund_p99_ns": percentile(&mut refund_ns, 0.99),
                "slots_visited": probe_after.slots_visited.saturating_sub(probe_before.slots_visited),
                "lock_wait_ns": probe_after.lock_wait_ns.saturating_sub(probe_before.lock_wait_ns),
            },
            "caller_exit": caller_exit_row,
            "target_exit": target_exit_row,
            "baseline_restored": true,
        }));
    }

    drop((
        caller_done,
        counter_get,
        handle,
        scheduler,
        tenant,
        caller_mod,
        holder_mod,
        victim_mod,
        modules,
        counter_mod,
    ));
    if runtime.used() != runtime_baseline {
        return Err(format!(
            "retire scaling leaked runtime resources: used={:?}, baseline={:?}",
            runtime.used(),
            runtime_baseline
        ));
    }

    Ok(json!({
        "fixed_config": {
            "table_capacity": RETIRE_TABLE_CAPACITY,
            "actor_capacity": RETIRE_ACTOR_CAPACITY,
            "workers": RETIRE_WORKERS,
        },
        "external_get_negative_control": {
            "requests_active_delta": neg_requests_active,
        },
        "levels": rows,
    }))
}

fn main() -> Result<(), String> {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let mut positional = Vec::new();
    let mut mailbox_only = false;
    let mut activation_rounds = ACTIVATION_ROUNDS;
    let mut i = 0;
    while i < raw_args.len() {
        match raw_args[i].as_str() {
            "--mailbox-only" => {
                mailbox_only = true;
                i += 1;
            }
            "--rounds" => {
                let val = raw_args
                    .get(i + 1)
                    .ok_or("--rounds requires a value")?
                    .parse::<usize>()
                    .map_err(|_| "invalid --rounds value".to_owned())?;
                activation_rounds = val.max(1);
                i += 2;
            }
            other => {
                positional.push(other.to_owned());
                i += 1;
            }
        }
    }
    let counter_dir = positional.first().ok_or(
        "usage: profile_kernel_hotspots [--mailbox-only] [--rounds N] <counter-artifact-dir> <retire-probe-bundle-dir> [actor-count]",
    )?;
    let (retire_bundle_dir, count_arg) = if mailbox_only {
        (None, positional.get(1))
    } else {
        let bundle = positional.get(1).ok_or(
            "usage: profile_kernel_hotspots [--mailbox-only] [--rounds N] <counter-artifact-dir> <retire-probe-bundle-dir> [actor-count]",
        )?;
        (Some(bundle.as_str()), positional.get(2))
    };
    let count = count_arg
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(10_000);
    let mailbox = profile_mailbox_cohorts(Path::new(counter_dir), count, activation_rounds)?;
    let mut out = json!({
        "mailbox_cohorts": mailbox,
    });
    if let Some(bundle_dir) = retire_bundle_dir {
        let retire = profile_retire_scaling(
            Path::new(counter_dir),
            Path::new(bundle_dir),
            &[0, 256, 2048],
            200,
        )?;
        out["retire_actor_scaling"] = retire;
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&out).map_err(|e| e.to_string())?
    );
    Ok(())
}
