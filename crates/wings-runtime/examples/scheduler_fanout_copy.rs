//! Cross-actor message copy & send/receive CPU fan-out probe (P0).
//!
//! Compares top-level `[int]` vs nested `[[int]]` (and record-embedded `[int]`)
//! across 1, 100, and 1,000 fan-out targets.
//!
//! Runs with `workers = 1` so the synchronous `burst` reply boundary cleanly splits
//! sender-side CPU (encoding/exporting & enqueuing) from receiver-side CPU
//! (decoding/importing, iterating, and sending acks).

use std::path::Path;
use std::time::{Duration, Instant};

use wings_runtime::{
    ActorSpawnPolicy, RequestOutcome, ResourceAccount, Resources, ScalarModule, Scheduler,
    SchedulerConfig, WingsAllocator, global_allocator_stats,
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

struct Case {
    label: &'static str,
    kind: i64,
    groups: i64,
    item_len: i64,
}

impl Case {
    fn expected_items(&self) -> i64 {
        if self.kind == 0 {
            1
        } else {
            self.groups * self.item_len
        }
    }
}

const CASES: [Case; 7] = [
    Case {
        label: "scalar_control",
        kind: 0,
        groups: 1,
        item_len: 1,
    },
    Case {
        label: "top_int_32",
        kind: 1,
        groups: 1,
        item_len: 32,
    },
    Case {
        label: "nested_int_1x32",
        kind: 2,
        groups: 1,
        item_len: 32,
    },
    Case {
        label: "top_int_64",
        kind: 1,
        groups: 1,
        item_len: 64,
    },
    Case {
        label: "nested_int_1x64",
        kind: 2,
        groups: 1,
        item_len: 64,
    },
    Case {
        label: "nested_int_4x64",
        kind: 2,
        groups: 4,
        item_len: 64,
    },
    Case {
        label: "record_int_64",
        kind: 3,
        groups: 1,
        item_len: 64,
    },
];

fn measure(directory: &Path, case: &Case, width: i64, rounds: i64) -> Result<(), String> {
    let limits = Resources {
        bytes: 1 << 30,
        processes: 2048,
        messages: 16_384,
        requests: 64,
    };
    let runtime = ResourceAccount::runtime(limits);
    // SAFETY: `directory` is a trusted Wings benchmark artifact passed via
    // `--trusted` and remains unchanged while loaded into `runtime`.
    let module = unsafe { ScalarModule::load_accounted(directory, &runtime) }?;
    let tenant = runtime.tenant_accounted(limits)?;
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            capacity: 2048,
            workers: 1,
            requests: 64,
            ..SchedulerConfig::default()
        },
    )?;
    let handle = scheduler.handle();
    handle.set_actor_policy(
        &module,
        ActorSpawnPolicy {
            heap_records: Some(512),
            limits: Some(Resources {
                bytes: 32 << 20,
                processes: 1,
                messages: 1024,
                requests: 64,
            }),
            outbound_tcp_policy: None,
        },
    )?;
    let root = handle.spawn_with_heap(
        &module,
        Resources {
            bytes: 128 << 20,
            ..limits
        },
        1024,
    )?;
    let timeout = Duration::from_secs(15);
    let request = |handler: &wings_runtime::HandlerId, args: &[i64]| -> Result<i64, String> {
        let mut pending = handle.request(root, handler, args, 50_000_000, timeout)?;
        match pending.wait(timeout)? {
            Some(RequestOutcome::Reply(v)) => Ok(v),
            other => Err(format!(
                "unexpected reply: {other:?}; faults: {:?}",
                handle.recent_faults()
            )),
        }
    };
    let setup = module.handler("setup")?;
    let burst = module.handler("burst")?;
    let total = module.handler("total")?;

    if request(&setup, &[width, case.kind, case.groups, case.item_len])? != width {
        return Err("setup width mismatch".into());
    }

    let wait_round = |expected: i64| -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            let got = request(&total, &[])?;
            if got == expected {
                return Ok(());
            }
            if got > expected || Instant::now() >= deadline {
                return Err(format!(
                    "expected total {expected}, got {got}; faults: {:?}",
                    handle.recent_faults()
                ));
            }
            std::thread::yield_now();
        }
    };

    // Warmup 1 round (triggers first-time SharedIntList promotion on top-level `[int]`).
    if request(&burst, &[case.kind])? != width {
        return Err("warmup burst mismatch".into());
    }
    wait_round(width * case.expected_items())?;

    let alloc_before = global_allocator_stats();
    let mut send_cpu_ns = 0u64;
    let mut recv_cpu_ns = 0u64;
    let wall_start = Instant::now();

    for round in 2..=rounds + 1 {
        let c0 = cpu_ns()?;
        if request(&burst, &[case.kind])? != width {
            return Err("burst reply mismatch".into());
        }
        let c1 = cpu_ns()?;
        wait_round(round * width * case.expected_items())?;
        let c2 = cpu_ns()?;
        send_cpu_ns += c1.saturating_sub(c0);
        recv_cpu_ns += c2.saturating_sub(c1);
    }

    let wall_ns = wall_start.elapsed().as_nanos() as u64;
    let alloc_after = global_allocator_stats();
    drop((setup, burst, total, handle, scheduler, module, tenant));
    if runtime.used() != Resources::default() {
        return Err(format!("runtime leak: {:?}", runtime.used()));
    }

    let deliveries = (rounds * width) as f64;
    #[cfg_attr(not(feature = "transfer-probe"), allow(unused_mut))]
    let mut out = serde_json::json!({
        "case": case.label,
        "probe_enabled": cfg!(feature = "transfer-probe"),
        "width": width,
        "rounds": rounds,
        "deliveries": rounds * width,
        "logical_int_bytes": case.expected_items() * 8,
        "wall_ns_per_delivery": wall_ns as f64 / deliveries,
        "send_cpu_ns_per_delivery": send_cpu_ns as f64 / deliveries,
        "recv_cpu_ns_per_delivery": recv_cpu_ns as f64 / deliveries,
        "total_cpu_ns_per_delivery": (send_cpu_ns + recv_cpu_ns) as f64 / deliveries,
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
        let copied = alloc_after
            .payload_copy_bytes
            .saturating_sub(alloc_before.payload_copy_bytes);
        out["allocations_per_delivery"] = serde_json::json!(allocs as f64 / deliveries);
        out["allocated_bytes_per_delivery"] = serde_json::json!(bytes as f64 / deliveries);
        out["payload_copy_bytes_per_delivery"] = serde_json::json!(copied as f64 / deliveries);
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
        return Err("usage: scheduler_fanout_copy --trusted ARTIFACT".into());
    }
    let directory = Path::new(&args[1]);
    let plan = [(1i64, 500i64), (100, 32), (1000, 8)];
    for &(width, rounds) in &plan {
        for case in &CASES {
            measure(directory, case, width, rounds)?;
        }
    }
    Ok(())
}
