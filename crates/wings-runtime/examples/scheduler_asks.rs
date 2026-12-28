//! High in-flight language `.ask` probe. Each actor spawns a child and
//! admits up to one window of requests. Three scenarios cover
//! immediate replies, delayed replies, and mass timeouts. Uses the
//! `examples/ask-load.wings` artifact.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::json;
use wings_runtime::{
    RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    WingsAllocator,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

const MAX_PER_ACTOR: usize = 200;
const MAX_INFLIGHT: usize = 16_000;
const FIRE_STEPS: u64 = 1 << 32;

struct StopSampling<'scope>(&'scope AtomicBool);

impl Drop for StopSampling<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct Scenario {
    name: &'static str,
    work: i64,
    timeout_ms: i64,
}

const SCENARIOS: [Scenario; 3] = [
    Scenario {
        name: "immediate_reply",
        work: 0,
        timeout_ms: 30_000,
    },
    Scenario {
        name: "delayed_reply",
        work: 20_000,
        timeout_ms: 60_000,
    },
    Scenario {
        name: "mass_timeout",
        work: 40_000,
        timeout_ms: 5,
    },
];

/// Count and the bucket bounds, in nanoseconds, that hold p50 and p99.
fn histogram_summary(histogram: &wings_runtime::HistogramSnapshot) -> serde_json::Value {
    json!({"count": histogram.count,
        "p50_le_ns": histogram.quantile_upper_ns(0.5),
        "p99_le_ns": histogram.quantile_upper_ns(0.99)})
}

fn read(
    handle: &wings_runtime::SchedulerHandle,
    pid: wings_runtime::SchedulerPid,
    handler: &wings_runtime::HandlerId,
) -> Result<i64, String> {
    match handle
        .request(pid, handler, &[], 1 << 20, Duration::from_secs(30))?
        .wait(Duration::from_secs(30))?
    {
        Some(RequestOutcome::Reply(value)) => Ok(value),
        other => Err(format!("unexpected read outcome: {other:?}")),
    }
}

fn run(directory: &Path, inflight: usize, window: usize) -> Result<(), String> {
    // The scheduler's request table holds at most 16,384 entries; stay below it
    // so a rejection is a real failure and not the table limit.
    if !(1..=MAX_INFLIGHT).contains(&inflight) {
        return Err(format!(
            "in-flight asks must be between 1 and {MAX_INFLIGHT}"
        ));
    }
    let fanout = inflight.div_ceil(MAX_PER_ACTOR);
    let count_for = |index: usize| inflight / fanout + usize::from(index < inflight % fanout);
    let offered = inflight as i64;
    let total = inflight.min(fanout * window) as i64;
    let mut reports = Vec::new();
    for scenario in &SCENARIOS {
        let limits = Resources {
            bytes: 1 << 40,
            processes: 2 * fanout as u64 + 8,
            messages: 1 << 20,
            requests: 16_384,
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
                capacity: 2 * fanout + 8,
                requests: 16_384,
                ..SchedulerConfig::default()
            },
        )?;
        let handle = scheduler.handle();
        let peer_tenant = runtime.tenant_accounted(limits)?;
        let peer = Scheduler::new(
            &peer_tenant,
            SchedulerConfig {
                workers: 1,
                capacity: 1,
                requests: 8,
                ..SchedulerConfig::default()
            },
        )?;
        let peer_handle = peer.handle();
        let peer_pid = peer_handle.spawn_with_heap(&module, limits, 64)?;
        // The child's message quota is its mailbox bound and must cover every ask
        // issued by its parent.
        handle.set_actor_policy(
            &module,
            wings_runtime::ActorSpawnPolicy {
                heap_records: Some(64),
                limits: Some(Resources {
                    bytes: 16 << 20,
                    processes: 2,
                    messages: 4096,
                    requests: 64,
                }),
                outbound_tcp_policy: None,
            },
        )?;
        let fire = module.handler("fire")?;
        let done = module.handler("done")?;
        let replies = module.handler("replies")?;
        let fences = module.handler("fences")?;
        let pids = (0..fanout)
            .map(|index| {
                handle.spawn_with_heap(
                    &module,
                    Resources {
                        bytes: 16 << 20,
                        processes: 2,
                        messages: 4096,
                        requests: count_for(index) as u64 + 8,
                    },
                    64,
                )
            })
            .collect::<Result<Vec<_>, _>>()?;

        let stop = AtomicBool::new(false);
        let peak_active = AtomicUsize::new(0);
        let peak_ready = AtomicUsize::new(0);
        let max_metrics_ns = AtomicU64::new(0);
        let started = Instant::now();
        let mut fire_requests = Vec::new();
        let mut heartbeats = Vec::new();
        let result = std::thread::scope(|scope| -> Result<(u64, u64, u64), String> {
            let _guard = StopSampling(&stop);
            scope.spawn(|| {
                while !stop.load(Ordering::Acquire) {
                    let start = Instant::now();
                    assert_eq!(read(&peer_handle, peer_pid, &done).unwrap(), 0);
                    heartbeats.push(start.elapsed().as_nanos() as u64);
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            scope.spawn(|| {
                while !stop.load(Ordering::Acquire) {
                    let call = Instant::now();
                    let metrics = handle.metrics();
                    max_metrics_ns.fetch_max(call.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    peak_active.fetch_max(metrics.requests_active, Ordering::Relaxed);
                    peak_ready.fetch_max(metrics.requests_ready, Ordering::Relaxed);
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            for (index, pid) in pids.iter().enumerate() {
                fire_requests.push(handle.request(
                    *pid,
                    &fire,
                    &[
                        count_for(index) as i64,
                        scenario.timeout_ms,
                        scenario.work,
                        window as i64,
                        1,
                    ],
                    FIRE_STEPS,
                    Duration::from_secs(120),
                )?);
            }
            for (index, request) in fire_requests.iter_mut().enumerate() {
                let outcome = request.wait(Duration::from_secs(120))?;
                if outcome != Some(RequestOutcome::Reply(count_for(index).min(window) as i64)) {
                    stop.store(true, Ordering::Release);
                    return Err(format!(
                        "fire did not report all asks sent: {outcome:?}; faults {:?}",
                        handle.recent_faults()
                    ));
                }
            }
            let sent_at = started.elapsed().as_nanos() as u64;
            let deadline = Instant::now() + Duration::from_secs(300);
            loop {
                let metrics = handle.metrics();
                if metrics.requests_active == 0 && metrics.requests_ready == 0 {
                    break;
                }
                if Instant::now() >= deadline {
                    stop.store(true, Ordering::Release);
                    return Err("asks did not drain within 300 s".into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            let mut completed = 0;
            let mut replied = 0;
            let drain_deadline = Instant::now() + Duration::from_secs(120);
            let mut drained = 0;
            while completed < total || drained < fanout as i64 {
                completed = 0;
                replied = 0;
                drained = 0;
                for pid in &pids {
                    completed += read(&handle, *pid, &done)?;
                    replied += read(&handle, *pid, &replies)?;
                    drained += read(&handle, *pid, &fences)?;
                }
                if Instant::now() >= drain_deadline {
                    stop.store(true, Ordering::Release);
                    return Err(format!("only {completed}/{total} completions delivered"));
                }
            }
            let finished_at = started.elapsed().as_nanos() as u64;
            stop.store(true, Ordering::Release);
            Ok((sent_at, finished_at, replied as u64))
        });
        let (sent_ns, finished_ns, replied) =
            result.map_err(|error| format!("{}: {error}", scenario.name))?;
        let metrics = handle.metrics();
        match scenario.name {
            "mass_timeout" => {
                if metrics.requests_timed_out + replied != total as u64
                    || metrics.requests_replied != replied
                {
                    return Err("timeout scenario lost an admitted request".into());
                }
            }
            _ => {
                if replied != total as u64 || metrics.requests_replied != total as u64 {
                    return Err(format!(
                        "{}: expected {total} replies, actors saw {replied}, metrics {}",
                        scenario.name, metrics.requests_replied
                    ));
                }
            }
        }
        // Every completion handed to an owner is also in the lifecycle histogram.
        let delivered = metrics.requests_replied
            + metrics.requests_timed_out
            + metrics.requests_cancelled
            + metrics.requests_failed;
        if metrics.latencies.ask_lifecycle.count != delivered {
            return Err(format!(
                "{}: {} lifecycle samples for {delivered} completions",
                scenario.name, metrics.latencies.ask_lifecycle.count
            ));
        }
        if metrics.requests_timed_out > 0 && metrics.latencies.ask_timeout_lag.count == 0 {
            return Err("mass_timeout recorded no timeout lag".into());
        }
        heartbeats.sort_unstable();
        reports.push(json!({
            "scenario": scenario.name,
            "asks": total,
            "offered": offered,
            "rejected": offered - total,
            "peer_samples": heartbeats.len(),
            "peer_p99_ns": heartbeats.get(heartbeats.len().saturating_sub(1) * 99 / 100),
            "peer_max_ns": heartbeats.last(),
            "drain_ms": (finished_ns - sent_ns) as f64 / 1_000_000.0,
            "fanout": fanout,
            "peak_requests_active": peak_active.load(Ordering::Relaxed),
            "peak_requests_ready": peak_ready.load(Ordering::Relaxed),
            "send_phase_ms": sent_ns / 1_000_000,
            "complete_ms": finished_ns / 1_000_000,
            "asks_per_second": (total as u64).saturating_mul(1_000_000_000) / finished_ns.max(1),
            "requests_replied": metrics.requests_replied,
            "requests_timed_out": metrics.requests_timed_out,
            "requests_cancelled": metrics.requests_cancelled,
            "requests_failed": metrics.requests_failed,
            "max_metrics_call_ns": max_metrics_ns.load(Ordering::Relaxed),
            "ask_lifecycle": histogram_summary(&metrics.latencies.ask_lifecycle),
            "ask_timeout_lag": histogram_summary(&metrics.latencies.ask_timeout_lag),
            "schedule_delay": histogram_summary(&metrics.latencies.schedule_delay),
            "execution_slice": histogram_summary(&metrics.latencies.execution_slice),
        }));
        drop((
            fire_requests,
            peer_handle,
            peer,
            peer_tenant,
            handle,
            scheduler,
            fire,
            done,
            replies,
            fences,
            module,
            tenant,
        ));
        if runtime.used() != Resources::default() {
            return Err("ask probe resource leak".into());
        }
    }
    println!("{}", json!({ "inflight": inflight, "scenarios": reports }));
    Ok(())
}

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let window = arguments
        .get(3)
        .map_or(MAX_PER_ACTOR, |value| value.parse().unwrap_or(0));
    if !(3..=4).contains(&arguments.len())
        || arguments[0] != "--trusted"
        || !(1..=MAX_PER_ACTOR).contains(&window)
    {
        eprintln!("usage: scheduler_asks --trusted ARTIFACT INFLIGHT(1..16000) [WINDOW(1..200)]");
        std::process::exit(2);
    }
    if let Err(error) = run(
        Path::new(&arguments[1]),
        arguments[2].parse().unwrap_or(0),
        window,
    ) {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
