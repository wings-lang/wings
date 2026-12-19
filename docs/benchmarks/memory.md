---
order: 4
---

# Memory and actor density

Local Apple M3 Pro, release, two workers, medians of five runs. Heap deltas use `WingsAllocator` usable bytes, not RSS or quota reservations.

## Idle scalar actors

| Scalar actors | Cold B/actor | After 10 rounds, B/actor | Spawn ns/actor |
|---|---:|---:|---:|
| 100,000 | 315 | 317 | 206 |
| 1,000,000 | 316 | Not measured | 210 |

`scheduler_sparse` takes its baseline after allocating the PID array. Each activation round sends `get` to every actor in batches of 32. The probe samples again after draining. A million idle actors do not represent a million live sockets. There is no paired BEAM result at this scale.

```bash
target/release/wings build examples/counter.wings -o target/counter
target/release/examples/scheduler_sparse --trusted target/counter 1000000
target/release/examples/scheduler_sparse --trusted target/counter 100000 --activate-all 10
```

## Heap-bearing actors

`scheduler_heap_memory` runs eight burst rounds on 4,096 actors with `str`, `[int]` and `map<int, str>` state. The table reports medians across nine release runs after one warmup on a shared Apple M3 Pro. Heap deltas include the PID array and latency samples. VM charges returned to zero after each run.

| Created | After burst | After clear and drain | Increase reclaimed | Wakeup p99 |
|---:|---:|---:|---:|---:|
| 715 B/actor | 2,667 B/actor | 779 B/actor | 96.7% | 43.0 µs |

```bash
target/release/wings build examples/heap-actor-probe.wings -o target/heap-actor-probe
target/release/examples/scheduler_heap_memory --trusted target/heap-actor-probe 4096 8
```

## Cross-actor transfer and local maps

`scheduler_transfer` runs one warm-up round and 32 measured rounds. Each fan-out waits for all 1,000 recipients to acknowledge. The local `map` case updates 128 keys 1,000 times per round.

| Workload | Wall µs/op | Allocations/op | Allocated B/op | Copied B/op |
|---|---:|---:|---:|---:|
| Scalar control | 0.802 | 1.12 | 674 | 0 |
| `bytes`, 64 KiB | 1.224 | 2.28 | 781 | 0 |
| `str`, 64 KiB | 1.216 | 2.28 | 780 | 0 |
| `json`, 10 B | 1.317 | 5.30 | 1,208 | 20 |
| `[int]`, iterate 32 elements | 1.384 | 2.09 | 681 | 0 |
| Local `map` update | 0.361 | 2.25 | 906 | 0 |

Wall time is `elapsed_ns / operations`, including acknowledgements and host polling. A separate `transfer-probe` run counts Rust allocations and payload copies, excluding warm-up and network encoding.

```bash
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe
cargo run --release --locked -p wings-vm --example scheduler_transfer -- --trusted target/transfer-probe 32
cargo run --release --locked -p wings-vm --features transfer-probe \
  --example scheduler_transfer -- --trusted target/transfer-probe 32
```

## Metrics and pending requests

- **Scrape Cost & In-Flight `.ask` Probes (local Apple M3 Pro, release, single bounded runs)**:
  - `scheduler_metrics` (1,000 to 1,000,000 idle actors plus one closed-loop request stream, 3 s with and 3 s without a 1 kHz `metrics()` scraper): scrape p50 `~1.5 µs`, request service p99 `~23 µs` in both windows. The once-per-second exact mailbox scan took up to `~94 ms` at 1,000,000 actors, on the scraper thread only.
  - `scheduler_asks` (`examples/ask-load.wings`, 2,000 asks across 10 owners and their children): immediate replies complete at `~606k asks/s`, delayed replies reach `1,819` pending asks at the sampled peak, and `5 ms` timeouts all report `Timeout` (the drain takes `~8.7 s` because children still run the already-queued work). These runs did not measure per-ask latency or timeout lag.
  - In a separate `scheduler_asks` run with a 16,384-slot request table, all 16,000 asks completed in each scenario. The sampled peak in the delayed-reply scenario was `5,809` simultaneous pending asks. The earlier 2,047 per-account ceiling is gone (see [Configuration and limits](../applications/limits.md)).
