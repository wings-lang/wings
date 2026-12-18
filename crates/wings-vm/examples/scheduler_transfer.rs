use std::time::{Duration, Instant};

use wings_vm::{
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

fn measure(
    directory: &std::path::Path,
    width: i64,
    kind: i64,
    size: i64,
    rounds: i64,
) -> Result<(), String> {
    let limits = Resources {
        bytes: 512 << 20,
        processes: 1024,
        messages: 4096,
        requests: 32,
    };
    let vm = ResourceAccount::vm(limits);
    let module = unsafe { ScalarModule::load_accounted(directory, &vm) }?;
    let tenant = vm.tenant_accounted(limits)?;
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
    let request = |handler: &wings_vm::HandlerId, args: &[i64]| {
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
    let run_round = |round: i64| -> Result<(), String> {
        if request(&burst, &[kind])? != per_round {
            return Err("incomplete dispatch".into());
        }
        let expected = round * per_round * size;
        let deadline = Instant::now() + timeout;
        loop {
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
    run_round(1)?;
    let previous = handle.metrics().latencies.gc_pause;
    let before = global_allocator_stats();
    let cpu_start = cpu_ns()?;
    let start = Instant::now();
    for round in 2..=rounds + 1 {
        run_round(round)?;
    }
    let elapsed = start.elapsed();
    let cpu = cpu_ns()? - cpu_start;
    let after = global_allocator_stats();
    let mut pauses = handle.metrics().latencies.gc_pause;
    for (bucket, base) in pauses.buckets.iter_mut().zip(previous.buckets) {
        *bucket -= base;
    }
    pauses.count = pauses.buckets.iter().sum();
    let used = vm.used().bytes;
    let expected = request(&module.handler("clear")?, &[])?;
    std::thread::sleep(Duration::from_millis(20));
    let idle = global_allocator_stats();
    let idle_used = vm.used().bytes;
    let wake = Instant::now();
    if request(&total, &[])? != expected {
        return Err("wrong total on wakeup".into());
    }
    let wake_ns = wake.elapsed().as_nanos();
    drop((burst, total, handle, scheduler, module, tenant));
    if vm.used() != Resources::default() {
        return Err(format!("resources retained: {:?}", vm.used()));
    }
    let operations = rounds * if width == 1 { 2 } else { per_round };
    let average = |count: u64| count as f64 / operations as f64;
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
    println!(
        "{}",
        serde_json::json!({
            "topology": match width { 0 => "local", 1 => "chain", _ => "fanout" },
            "targets": width, "kind": (["bytes", "str", "int_list", "json", "map"][kind as usize]),
            "size": size, "rounds": rounds, "operations": operations,
            "elapsed_ns": elapsed.as_nanos(), "cpu_ns_per_op": average(cpu),
            "allocations_per_op": counters[0],
            "allocated_bytes_per_op": counters[1],
            "payload_copy_bytes_per_op": counters[2],
            "gc_count": pauses.count, "gc_p99_upper_ns": pauses.quantile_upper_ns(0.99),
            "heap_before_bytes": before.usable_bytes, "heap_after_bytes": after.usable_bytes,
            "heap_idle_bytes": idle.usable_bytes, "vm_after_bytes": used, "vm_idle_bytes": idle_used,
            "wake_ns": wake_ns, "vm_exit_bytes": vm.used().bytes,
        })
    );
    Ok(())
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
        for kind in [0, 1] {
            for size in [256, 4096, 65536] {
                measure(directory, width, kind, size, rounds)?;
            }
        }
        measure(directory, width, 2, 32, rounds)?;
        measure(directory, width, 3, 10, rounds)?;
    }
    measure(directory, 0, 4, 1, rounds)
}
