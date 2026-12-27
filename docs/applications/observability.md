---
order: 6
---

# Metrics and diagnostics

```sh
curl -fsS http://127.0.0.1:9090/metrics
curl -fsS http://127.0.0.1:9090/faults
```

## Metrics and admin plane

`wings-runtime serve --http` serves business RPC routes plus `GET /healthz` (`503` while draining) and [`GET /readyz`](serve.md). Detailed diagnostics (`GET /metrics`, `GET /faults`, and `GET /info`) are isolated to the dedicated `--admin-http <ip:port>` listener and are never exposed on the business HTTP listener. Non-loopback `--admin-http` bindings require an explicit bearer token via `--admin-token <token>` or `WINGS_ADMIN_TOKEN` (loopback bindings also enforce a token when configured); missing or invalid tokens return `401 Unauthorized`.

`GET /metrics` returns the same read-only snapshot as `SchedulerHandle::metrics()` in JSON. It includes workers, drain and shutdown status, actor and message counts, occupied external ingress reply slots (`ingress_replies_active`, distinct from in-language `.ask` slots `requests_active`/`requests_ready`), `outbound_tcp_denied` policy denials, faults, pending timers, `.ask` outcomes, latency samples, `WingsAllocator` requested, usable and slack bytes, and process RSS when available.

`queued_messages` is an O(1) sum of thread-sharded gauges. Mailboxes update them on push, pop, restore and retirement. The snapshot reads shards in sequence, while `drain()` checks mailboxes, active actors, timers, pending requests, in-flight host I/O (`remaining_host_io`), deferred replies (`remaining_deferred_replies`), and monitor notifications directly to confirm completion.

`rejected_messages` counts external scheduler submissions refused during drain, on request table exhaustion, or by resource admission. The companion `rejections` object breaks down those refusals by `draining`, `request_table_full`, account level (`runtime_quota`, `tenant_quota`, `process_quota`), and exhausted dimension (`quota_bytes`, `quota_processes`, `quota_messages`, `quota_requests`). Resource exhaustion errors also report the account level, exhausted dimension, requested amount, limit, and current usage. Invalid arguments and unknown routes do not count. HTTP 503 also covers unavailable actors, so compare both counters when investigating overload.

`reactor_wake_writes` counts successful pipe writes to wake network reactors, including connection handoffs. A shard checks for new notifications before sleeping. Replies arriving while it is active can share a poll cycle without a pipe write, so this counter is not a request count.

## Latency and faults

For first-line read-only triage against a running `--admin-http` listener, run:

```sh
wings-runtime inspect 127.0.0.1:9090 --token "$WINGS_ADMIN_TOKEN"
```

`wings-runtime inspect` reads `/info` (bounded to 4 MiB; add `--json` for raw JSON) using the shared `RuntimeInfoSnapshot` schema (`schema_version: 1`) and strictly validates required fields, schema version, and histogram counts rather than defaulting missing values to `0`. Optional unavailable values (such as `process_rss_bytes` or unsampled latency p99/max) render explicitly as `n/a`, and external ingress reply slots (`ingress`) are reported separately from in-language `.ask` slots (`ask`). For multi-sample differential profiling, `wings-examples` also provides `python3 scripts/diagnose.py http://127.0.0.1:9090 --seconds 5`. For remote access, terminate TLS at a reverse proxy in front of `--admin-http` and enforce bearer token authentication. No message bodies or fault payloads are exported by these tools.

Compare changes in scheduling delay and queue depth with routed 503 stages (`entry` or `target`). Check sampled handlers for CPU-heavy work, `gc_pause` for collection time and `fault_reports_recorded` for failures. Confirm restarts with supervisor logs. If `host_io_inflight` stays high while execution times are low, check upstream timing and deadlines. This gauge counts admitted asynchronous jobs, including queued work, not idle sockets. Two samples cannot identify a particular PID or prove an external service was slow.

Each histogram in `latencies` contains `count`, `sum_ns`, the exact `max_ns`, and 28 **non-cumulative** bucket counts. The first upper bound is 256 ns, each subsequent finite bound doubles, and the final bucket is unbounded. A finite bucket's upper bound is an estimate of the quantile, not an exact duration.

| Field | Interval | Samples |
| --- | --- | --- |
| `ask_lifecycle` | `.ask` until completion is queued for its owner | All |
| `ask_timeout_lag` | Deadline to actual timeout | All timeouts |
| `execution_slice` | Worker running a handler or preemption slice | 1 in 64 |
| `schedule_delay` | Actor becoming runnable until a worker claims it | 1 in 16 queue positions |
| `gc_pause` | Process-wide garbage collection | All |

`schedule_delay` only measures the wait of the message that woke the actor. Timing every message or stamping sampled slots reduced throughput by 5 to 9% in the closed-loop probe. Rows in `handlers` report `samples`, `sum_ns` and `max_ns` per actor and handler. Each worker keeps append-only atomic rows, so snapshots do not take a recording lock. The sampled mean is `sum_ns / samples` when `samples` is nonzero. `SchedulerConfig::lock_statistics_sample_stride` allows power-of-two sampling to skip clock reads on unsampled lock acquisitions.

Actor faults enter a 64-record `FaultReport` ring (`recent_faults()` / `drain_faults()`). Each report includes `source_line`, the 1-based declaration line of the failing handler recorded in the module manifest, when compiled from source, and `call_stack`, the active managed call frames from innermost to outermost with each function's name and declaration line. The runtime retains the 32 most recent frames in a ring, so deep recursion keeps the innermost frames; inlined leaf calls are attributed to the enclosing frame. To look up an individual Rooms or Agent request, use the [gateway access log](gateway.md). Relocatable objects also contain DWARF line tables with source file and 1-based line per instruction for external debuggers and profilers.

Set `WINGS_PROFILER=1` before starting `wings-runtime` (or call `set_profiler_enabled(true)` when embedding) to emit low-overhead kernel timeline spans (`kdebug_signpost` on macOS, `ftrace` `trace_marker` on Linux) for `WorkerClaim`, `ActorGc`, `SafepointPreempt`, and `ReactorPoll`. When unset, span sites perform only a relaxed atomic load.

## Prometheus

The runtime serves JSON only. For text exposition, run the optional [wings-metrics exporter](https://github.com/wings-lang/wings-metrics/tree/5fe54d72989bf16379d68cd7b381c7608c474666#prometheus-exporter) from that checkout with Python 3.9+:

```sh
python3 tools/prometheus.py --vm-port 9090 --listen 9108
```

Point the local scraper at `http://127.0.0.1:9108/metrics`. The exporter reads the loopback `--admin-http` endpoint (`127.0.0.1:9090/metrics`) on each scrape, converts nanoseconds to seconds and accumulates histogram buckets. It returns `502` for invalid snapshots, snapshots larger than 4 MiB or a failed upstream request. The runtime and Wings applications do not need Python.

## Graceful drain

Stops accepting new host messages and waits up to the supplied timeout for active handlers, queued messages, timers, pending actor requests and ready monitor notifications. Watches of still-live actors do not delay shutdown. Embedders should quiesce submissions that raced with `begin_drain` before calling `drain`. A timed-out drain reports the remaining work rather than cancelling it. On `SIGTERM` or `SIGINT`, TCP/HTTP `serve` drains connections, gives the scheduler up to another 250 ms, and logs an incomplete drain before closing the scheduler.
