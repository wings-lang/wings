---
order: 4
---

# Memory and actor density

A local `scheduler_sparse` run measured about 560 B of heap per idle scalar actor at one million actors. This was not paired with BEAM and does not represent one million live sockets.

## Activate and return to idle

Run `scheduler_sparse --trusted ARTIFACT 100000 --activate-all 10` with the counter artifact. `--activate-all` takes an optional round count (1–100, default 1). The probe allocates the PID vector before measuring the heap baseline, samples after spawn, exercises a small subset, then sends `get` to every actor in groups of 32 each round. It drains before sampling again. The JSON field `activation_rounds` records the round count.

In one local Apple Silicon release comparison with two workers and the same artifact, compacting the mailbox and reclaiming older idle chunks reduced the cold sample from 579 to 515 B/actor and the sample after ten rounds from 1,220 to 518 B/actor. Both runs refunded all reservations on shutdown. These are `WingsAllocator` usable heap deltas, not RSS, quota reservations or a paired BEAM comparison.

## Metrics and pending requests

- **Scrape Cost & In-Flight `.ask` Probes (local Apple M3 Pro, release, single bounded runs)**:
  - `scheduler_metrics` (1,000 to 1,000,000 idle actors plus one closed-loop request stream, 3 s with and 3 s without a 1 kHz `metrics()` scraper): scrape p50 `~1.5 µs`, request service p99 `~23 µs` in both windows. The once-per-second exact mailbox scan took up to `~94 ms` at 1,000,000 actors, on the scraper thread only.
  - `scheduler_asks` (`examples/ask-load.wings`, 2,000 asks across 10 owners and their children): immediate replies complete at `~606k asks/s`, delayed replies reach `1,819` pending asks at the sampled peak, and `5 ms` timeouts all report `Timeout` (the drain takes `~8.7 s` because children still run the already-queued work). These runs did not measure per-ask latency or timeout lag.
  - In a separate `scheduler_asks` run with a 16,384-slot request table, all 16,000 asks completed in each scenario. The sampled peak in the delayed-reply scenario was `5,809` simultaneous pending asks. The earlier 2,047 per-account ceiling is gone (see [Configuration and limits](../applications/limits.md)).

## Heap-bearing actors and payload transfer

- `scheduler_heap_memory` (`examples/heap-actor-probe.wings` vs. `examples/counter.wings`) tracks `WingsAllocator` heap delta, OS RSS/footprint, VM quota usage, and wakeup latency across create, burst (`str`, `[int]`, `map<int, str>`), clear/drain, reactivation, and exit. In five local Apple Silicon release runs with 1,000 actors and 8 burst rounds, heap usage rose from `1,136 B/actor` at creation to `3,076 B/actor` after the burst. Clearing state, tightening idle heap/mailbox shrinking, and flushing worker allocator counters on idle brought it down to `1,204 B/actor`, reclaiming `96.5%` of the increase (`(3,076 - 1,204) / (3,076 - 1,136)`), with first-wakeup p50 `7.1–8.5 µs` and p99 `18.8–42.4 µs`. VM byte usage returned to `0` on exit.
- `scheduler_payload_transfer` (`examples/string-values.wings`) measures repeated large-payload (`>= 256 B`) delivery/echo latency, allocator delta, and JSON serialization overhead separately from internal buffer sharing.

## Cross-actor transfer

```bash
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe
cargo run --release --locked -p wings-vm --features transfer-probe \
  --example scheduler_transfer -- --trusted target/transfer-probe 8
```

After a warm-up round, each round waits for acknowledgements from C in A → B → C or from all 100 or 1,000 fan-out targets. At each topology width, the probe first runs a `scalar_control` baseline so `payload_cpu_ns_per_op`, `payload_allocations_per_op`, and `payload_allocated_bytes_per_op` separate payload transfer overhead from acknowledgement and host polling (`host_polls`). Inputs are reused: `bytes` and ASCII `str` at 256 B, 4 KiB and 64 KiB, a 32-element `[int]`, and a 10-byte `json` document. The separate actor-local `map` case updates 128 keys 1,000 times per round. One operation is a payload hop or a map update, not an acknowledgement.

The opt-in counters include successful Rust allocations and reallocations. Copy bytes count buffer promotion and inline export/import, including scalar list elements, not allocator moves or protocol encoding. GC p99 is a histogram upper bound (`null` without a finite sample). `heap_drop_bytes`, `heap_drop_ratio`, and `vm_drop_bytes` compare allocator heap and VM quota before and after clearing separately; `wake_ns` measures the first root query after a 20 ms pause. Routing payload-bearing messages through reusable worker fibers (with compact `EnvelopePayload` variants and single-reserve scalar list export) reduced local Apple Silicon 1,000-target fan-out `bytes`/`str` transfer time to `~2.7–2.9 µs/op` (`~0.8–1.0 µs/op` net of `scalar_control`, `0 B` copied, GC p99 `4,096 ns`), `[int]` to `~4.4 µs/op`, and `json` to `~2.7 µs/op`. The probe checks that VM usage returns to zero on exit. Do not use an instrumented build for throughput acceptance.
