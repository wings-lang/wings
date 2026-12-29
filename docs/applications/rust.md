---
order: 4
---

# Embed in Rust

Load trusted native artifacts in a Rust process and route messages through `SchedulerHandle`. The host supplies I/O and resource policy.

## Start a scheduler

```rust
let limits = Resources {
    bytes: 128 << 20,
    processes: 64,
    messages: 256,
    requests: 64,
};
let runtime = ResourceAccount::runtime_accounted(limits).unwrap();
{
    let tenant = runtime.tenant_accounted(limits).unwrap();
    let (modules, _) =
        unsafe { ScalarModule::load_bundle_accounted(bundle_dir, &runtime) }.unwrap();
    let scheduler = Scheduler::new(
        &tenant,
        SchedulerConfig {
            workers: 2,
            capacity: 32,
            requests: 32,
            ..SchedulerConfig::default()
        },
    )
    .unwrap();
    let handle = scheduler.handle();
    handle.register_modules(&modules).unwrap();
}
```

This excerpt uses `bundle_dir` from the caller. The [complete host example](../../crates/wings-runtime/examples/mvp_runtime.rs) spawns the entry actor, sends `boot` and checks the reply.

## Send and stop

For one-way traffic to a single PID and handler, `handle.send_batch(pid, &handler, &rows, max_steps)` accepts 1–8 rows of up to four scalar arguments each (`&[[i64; N]]`). `max_steps` applies to each message. The call validates the batch and reserves quota for all rows before publishing. `Ok(n)` commits a nonempty FIFO prefix that fits the current chunk. Retry only `&rows[n..]`. An error commits no rows from this call. Use smaller batches when quota is tight.

Use `send_values` for one-way calls, `request_values` for replies and `stop(pid)` to retire an instance. The host can supervise children with `SchedulerSupervisor`.

`ResourceAccount::used()` returns exact usage after draining per-thread credit caches and holds the shared gate; use it for admission and assertions. `ResourceAccount::used_approx()` is observation-only: it reads the counters without the gate or drain and may overcount by the per-thread credit cache (at most 2 MiB bytes, 8,192 messages, 1,024 requests).

[Host capabilities](hostcall.md)
