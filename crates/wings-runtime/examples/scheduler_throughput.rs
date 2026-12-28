//! Closed-loop message throughput through the scheduler: producer threads
//! `send` a fixed number of one-way `set` messages to a set of counter actors,
//! then the run waits until every message has been handled. The result is
//! messages per second, taken over several repetitions so builds can be
//! compared by their medians. It exercises the push, pop and quota paths and
//! nothing else, so a few nanoseconds per message show up.
//!
//! Usage: `scheduler_throughput --trusted <counter artifact> [WORKERS] [ACTORS] [PER_ACTOR] [REPS] [PRODUCERS] [burst|round-robin|shared|batched|mixed]`

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use wings_runtime::{
    ResourceAccount, Resources, ScalarModule, Scheduler, SchedulerConfig,
    SchedulerContentionMetrics, SchedulerLockMetrics, WingsAllocator,
};

#[global_allocator]
static GLOBAL_ALLOCATOR: WingsAllocator = WingsAllocator::new();

fn limits(actors: u64) -> Resources {
    Resources {
        bytes: 1 << 34,
        processes: actors + 4,
        messages: 1 << 22,
        requests: 1024,
    }
}

struct Sample {
    rate: f64,
    send_rate: f64,
    migrations: u64,
    latencies: Vec<u64>,
    lock_stats: Option<Value>,
}

fn lock_metrics_json(value: SchedulerLockMetrics) -> Value {
    json!({
        "acquisitions": value.acquisitions,
        "wait_ns": value.wait_ns,
        "held_ns": value.held_ns,
        "max_wait_ns": value.max_wait_ns,
        "max_held_ns": value.max_held_ns,
    })
}

fn contention_json(value: SchedulerContentionMetrics) -> Value {
    json!({
        "contended": value.contended_acquisitions,
        "failed": value.failed_attempts,
        "yields": value.yield_calls,
        "wait_ns": value.wait_ns,
        "max_wait_ns": value.max_wait_ns,
    })
}

fn one_run(
    directory: &Path,
    workers: usize,
    actors: usize,
    per_actor: usize,
    producers: usize,
    mode: &str,
    observe_locks: bool,
) -> Result<Sample, String> {
    let runtime = ResourceAccount::runtime(limits(actors as u64));
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits(actors as u64))?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers,
            capacity: actors + 4,
            requests: 64,
            lock_statistics: observe_locks,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    let set = module.handler("set")?;
    let get = module.handler("get")?;
    let pids = (0..actors)
        .map(|_| {
            handle.spawn(
                &module,
                Resources {
                    messages: per_actor as u64 + 1,
                    ..limits(actors as u64)
                },
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let heartbeat = (mode == "mixed")
        .then(|| handle.spawn(&module, limits(actors as u64)))
        .transpose()?;
    let mut latencies = Vec::new();
    let started = Instant::now();
    std::thread::scope(|scope| -> Result<(), String> {
        let mut jobs = Vec::with_capacity(producers);
        for producer in 0..producers {
            let handle = &handle;
            let pids = &pids;
            let set = &set;
            jobs.push(scope.spawn(move || {
                let send = |index: usize| {
                    handle
                        .send(pids[index], set, &[7], 64)
                        .expect("send within the actor's message quota");
                };
                let assigned = (producer..pids.len()).step_by(producers);
                match mode {
                    "burst" => {
                        for index in assigned {
                            for _ in 0..per_actor {
                                send(index);
                            }
                        }
                    }
                    "batched" => {
                        let rows = [[7]; 8];
                        for pid in pids.iter() {
                            let mut left = (producer..per_actor).step_by(producers).len();
                            while left != 0 {
                                left -= handle
                                    .send_batch(*pid, set, &rows[..left.min(rows.len())], 64)
                                    .unwrap();
                            }
                        }
                    }
                    "shared" => {
                        for _ in (producer..per_actor).step_by(producers) {
                            (0..pids.len()).for_each(send);
                        }
                    }
                    _ => {
                        for _ in 0..per_actor {
                            assigned.clone().for_each(send);
                        }
                    }
                }
            }));
        }
        if let Some(pid) = heartbeat {
            let mut last = started;
            while jobs.iter().any(|job| !job.is_finished()) {
                if last.elapsed() < Duration::from_micros(50) {
                    std::hint::spin_loop();
                    continue;
                }
                last = Instant::now();
                let timeout = Duration::from_secs(5);
                let mut request = handle.request(pid, &get, &[], 64, timeout)?;
                if request.wait(timeout)? != Some(wings_runtime::RequestOutcome::Reply(0)) {
                    return Err("heartbeat failed".into());
                }
                latencies.push(last.elapsed().as_nanos() as u64);
            }
        }
        Ok(())
    })?;
    let sent = started.elapsed().as_secs_f64();
    // Each actor's reply is queued behind its `set` messages (per-sender FIFO),
    // so it arrives only after all of them were handled.
    for pid in &pids {
        let mut request = handle.request(*pid, &get, &[], 64, Duration::from_secs(60))?;
        match request.wait(Duration::from_secs(60))? {
            Some(wings_runtime::RequestOutcome::Reply(7)) => {}
            other => return Err(format!("unexpected counter: {other:?}")),
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    let expected = actors * per_actor + actors + latencies.len();
    if handle.metrics().completed_messages != expected as u64 {
        return Err("unexpected completed message count".into());
    }
    let mut migrations = 0;
    for pid in pids {
        migrations += handle.snapshot(pid)?.migrations;
    }
    drop(scheduler);
    let lock_stats = if observe_locks {
        let mut rows = Vec::with_capacity(workers);
        for worker in 0..workers {
            if let Some(value) = handle.lock_statistics(worker)? {
                rows.push(json!({
                    "worker": worker,
                    "claim": lock_metrics_json(value.claim),
                    "start": lock_metrics_json(value.start),
                    "snapshot": lock_metrics_json(value.snapshot),
                    "finish": lock_metrics_json(value.finish),
                    "worker_cpu_ns": match value.worker_cpu {
                        wings_runtime::SchedulerWorkerCpu::Nanoseconds(ns) => Some(ns),
                        _ => None,
                    },
                }));
            }
        }
        let contention = handle.contention_statistics().map(|c| {
            json!({
                "fast_slot": contention_json(c.fast_slot),
                "mailbox": contention_json(c.mailbox),
            })
        });
        Some(json!({"workers": rows, "contention": contention}))
    } else {
        None
    };
    drop((handle, set, get, module, tenant));
    if runtime.used() != Resources::default() {
        return Err("throughput probe resource leak".into());
    }
    let messages = (actors * per_actor) as f64;
    Ok(Sample {
        rate: messages / elapsed,
        send_rate: messages / sent,
        migrations,
        latencies,
        lock_stats,
    })
}

fn main() {
    let mut observe_locks = false;
    let mut arguments = Vec::new();
    for arg in std::env::args().skip(1) {
        if arg == "--observe-locks" {
            observe_locks = true;
        } else {
            arguments.push(arg);
        }
    }
    if !(2..=8).contains(&arguments.len()) || arguments[0] != "--trusted" {
        eprintln!(
            "usage: scheduler_throughput [--observe-locks] --trusted ARTIFACT [WORKERS] [ACTORS] [PER_ACTOR] [REPS] [PRODUCERS] [burst|round-robin|shared|batched|mixed]"
        );
        std::process::exit(2);
    }
    let number = |index: usize, default: usize| {
        arguments
            .get(index)
            .and_then(|value| value.parse().ok())
            .unwrap_or(default)
    };
    let (workers, actors, per_actor, reps) =
        (number(2, 2), number(3, 64), number(4, 4000), number(5, 7));
    let producers = number(6, workers);
    let mode = arguments.get(7).map_or("burst", String::as_str);
    if !(1..=64).contains(&producers)
        || reps == 0
        || actors == 0
        || per_actor == 0
        || actors.saturating_mul(per_actor) >= 1 << 22
        || !matches!(
            mode,
            "burst" | "round-robin" | "shared" | "batched" | "mixed"
        )
    {
        eprintln!("invalid workload, expected 1..=64 producers and fewer than 2^22 messages");
        std::process::exit(2);
    }
    let mut rates = Vec::new();
    let mut send_rates = Vec::new();
    let mut migrations = Vec::new();
    let mut beats = Vec::new();
    let mut last_locks = None;
    for _ in 0..reps {
        match one_run(
            Path::new(&arguments[1]),
            workers,
            actors,
            per_actor,
            producers,
            mode,
            observe_locks,
        ) {
            Ok(sample) => {
                rates.push(sample.rate);
                send_rates.push(sample.send_rate);
                migrations.push(sample.migrations);
                beats.extend(sample.latencies);
                last_locks = sample.lock_stats;
            }
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }
    rates.sort_by(f64::total_cmp);
    send_rates.sort_by(f64::total_cmp);
    migrations.sort_unstable();
    beats.sort_unstable();
    let mut report = json!({
        "workers": workers, "producers": producers, "actors": actors, "per_actor": per_actor,
        "mode": mode, "heartbeat_samples": beats.len(),
        "heartbeat_p99_ns": beats.get(beats.len() * 99 / 100),
        "send_per_second_median": send_rates[reps / 2], "migrations_median": migrations[reps / 2],
        "reps": reps, "messages_per_second_median": rates[rates.len() / 2],
        "min": rates[0], "max": rates[rates.len() - 1],
    });
    if let Some(locks) = last_locks {
        report["lock_statistics"] = locks;
    }
    println!("{report}");
}
