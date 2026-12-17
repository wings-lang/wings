---
order: 6
---

# Metrics and diagnostics

```sh
curl -s http://127.0.0.1:8080/metrics/prometheus
curl -s http://127.0.0.1:8080/faults
```

## Metrics

`rejected_messages` counts external scheduler submissions refused during drain, on request table exhaustion, or by resource admission. Invalid arguments and unknown routes do not count. HTTP 503 also covers unavailable actors, so compare both counters when investigating overload.

`reactor_wake_writes` (`wings_vm_reactor_wake_writes_total`) counts successful pipe writes to wake network reactors, including connection handoffs. A shard checks for new notifications before sleeping. Replies arriving while it is active can share a poll cycle without a pipe write, so this counter is not a request count.

`SchedulerHandle::metrics()` returns a read-only `SchedulerMetrics` snapshot (workers, draining/closed state, live/active actors, queued/completed/failed/rejected messages, fault count, pending `.ask` requests and their reply/timeout/cancel/failure totals, pending timers, five latency histograms, `WingsAllocator` requested/usable/fragmentation bytes, and process RSS) with Prometheus text export (`wings_vm::prometheus(&snapshot)`). `queued_messages` is read in O(1) from a thread-sharded gauge that every mailbox updates on push, pop, restore and retirement; it is a sampled sum (shards are read one after another), while `drain()` still confirms completion with an exact scan of the mailboxes.
  The latency histograms use fixed power-of-two nanosecond buckets (the first holds everything up to 256 ns, so quantiles are upper bounds that can overstate by up to 2x) and are exported in Prometheus histogram form: `wings_vm_ask_lifecycle_seconds` (an `.ask` call until its completion is queued for the owner), `wings_vm_ask_timeout_lag_seconds` (how far past its deadline a request was when it was timed out), `wings_vm_execution_slice_seconds` (a worker running one handler or preemption slice, sampled one in 64), `wings_vm_schedule_delay_seconds` (an actor becoming runnable until a worker claims it, sampled at one in 16 queue positions; this is how long the message that woke the actor waited in its mailbox, which is the only queue wait recorded because timing every message, or stamping a sampled subset of slots, cost 5 to 9% of message throughput in the closed-loop probe), and `wings_vm_gc_pause_seconds` (process-wide, like the allocator counters).

Each histogram also reports its exact maximum as `<name>_max`. `SchedulerMetrics.handlers` and `wings_vm_handler_execution_seconds{actor,handler}` give the sampled execution time per actor handler as a count, sum and maximum (about one call in 64, so divide nothing: the mean is `sum / count`). Optional lock contention observation supports power-of-two timing sampling (`SchedulerConfig::lock_statistics_sample_stride`) to skip `Instant::now()` on unsampled acquisitions. Managed actor faults also append structured `FaultReport` records into a bounded 64-entry ring buffer (`recent_faults()` / `drain_faults()`).

`wings-vm serve --http` exposes `GET /healthz` (`503` while draining), [`GET /readyz`](serve.md), `GET /metrics`, `GET /metrics/prometheus`, and `GET /faults`. To look up an individual Rooms or Agent request, use the [gateway access log](gateway.md).

## Graceful drain

Stops accepting new host messages and waits up to the supplied timeout for active handlers, queued messages, timers, pending actor requests and ready monitor notifications. Watches of still-live actors do not delay shutdown. Embedders should quiesce submissions that raced with `begin_drain` before calling `drain`. A timed-out drain reports the remaining work rather than cancelling it. On `SIGTERM` or `SIGINT`, TCP/HTTP `serve` drains connections, gives the scheduler up to another 250 ms, and logs an incomplete drain before closing the scheduler.
