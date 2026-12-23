---
order: 4
---

# Memory and actor density

Local Apple M3 Pro, release, two workers, medians of five runs. Heap deltas use `WingsAllocator` usable bytes, not RSS or quota reservations.

## Idle scalar actors

| Scalar actors | Cold B/actor | After 10 rounds, B/actor | Spawn ns/actor |
|---|---:|---:|---:|
| 100,000 | 243 | 325 | 199 |
| 1,000,000 | 244 | Not measured | 202 |

`scheduler_sparse` takes its baseline after allocating the PID array. Each activation round sends `get` to every actor in batches of 32. The probe samples again after draining. A million idle actors do not represent a million live sockets.

```bash
target/release/wings build examples/counter.wings -o target/counter
target/release/examples/scheduler_sparse --trusted target/counter 1000000
target/release/examples/scheduler_sparse --trusted target/counter 100000 --activate-all 10
```

`scripts/beam_million_idle.escript` spawns the same number of idle BEAM processes and reports the `erlang:memory(total)` and `erlang:memory(processes)` deltas. One local Apple M3 Pro run with 1,000,000 actors:

| Runtime | Idle actors | Bytes/actor | Measure |
|---|---:|---:|---|
| Wings | 1,000,000 | 244 | `WingsAllocator` heap delta (`scheduler_sparse`) |
| BEAM, OTP 29 | 1,000,000 | 2,690 | `erlang:memory(total)` delta |

```bash
escript scripts/beam_million_idle.escript 1000000
```

The Wings process RSS after creation was 265 B/actor. The BEAM figure is the VM total-memory delta. These are single local measurements, not paired acceptance runs.

## Capacity under a fixed quota

The runtime and tenant each have a 64 MiB limit. Each process can use up to 4 MiB; the scheduler has 100,000 slots. Reserve 1 MiB, spawn until the first quota rejection, then release that reserve for wakeups. First delivery measures submission to host observation in batches of 32 for the actors first woken in each phase. RSS includes the whole process; heap deltas exclude the PID array.

| Woken | Actors | Heap B/actor | RSS (MiB) | First p99 (µs) | First p99.9 (µs) |
|---:|---:|---:|---:|---:|---:|
| 0% | 47,094 | 243 | 14.64 | N/A | N/A |
| 1% | 47,094 | 244 | 14.91 | 33.4 | 35.9 |
| 10% | 47,094 | 251 | 15.27 | 21.1 | 27.3 |
| 100% | 47,094 | 323 | 18.84 | 20.9 | 44.1 |

Under the same limits the control with prepaid prefetch admitted and woke 29,952 actors. On-demand prefetch and deferred queue allocation increased capacity by 57.2%. Queue controls remain resident after first delivery: after ten full rounds on 100,000 actors, each used 325 B versus 309 B in the control.

```bash
target/release/examples/scheduler_sparse --trusted target/counter --capacity
```

## Heap-bearing actors

`scheduler_heap_memory` runs eight burst rounds on 4,096 actors with `str`, `[int]` and `map<int, str>` state. The table reports medians across five release runs after one warmup on a shared Apple M3 Pro. Heap deltas include the PID array and latency samples. Runtime charges returned to zero after each run.

| Created | After burst | After clear and drain | Increase reclaimed | Wakeup p99 |
|---:|---:|---:|---:|---:|
| 263 B/actor | 2,696 B/actor | 552 B/actor | 88.1% | 14.5 µs |

Zero-argument heap-bearing actors share a per-module initial heap template until first activation. The created column therefore reflects actor and mailbox metadata plus one shared template; the first activation materializes each actor's private heap from prepaid quota.

```bash
target/release/wings build examples/heap-actor-probe.wings -o target/heap-actor-probe
target/release/examples/scheduler_heap_memory --trusted target/heap-actor-probe 4096 8
```

## Cross-actor transfer and local maps

`scheduler_transfer` runs one warm-up round and 32 measured rounds. Each fan-out waits for all 1,000 recipients to acknowledge. The local `map` case updates 128 keys 1,000 times per round.

| Workload | Wall µs/op | Allocations/op | Allocated B/op | Copied B/op |
|---|---:|---:|---:|---:|
| Scalar control | 0.822 | 1.12 | 672 | 0 |
| `bytes`, 64 KiB | 1.262 | 2.28 | 779 | 0 |
| `str`, 64 KiB | 1.268 | 2.28 | 780 | 0 |
| `json`, 10 B | 1.240 | 2.13 | 758 | 0 |
| `json`, 32,770 B | 1.256 | 2.21 | 770 | 0 |
| `[int]`, iterate 32 elements | 1.429 | 2.09 | 681 | 0 |
| Local `map` update | 0.342 | 2.12 | 851 | 0 |
| `map` update with snapshot reads | 0.429 | 2.25 | 906 | 0 |

The same canonical JSON document is sent repeatedly. The first promotion to immutable shared storage occurs during warm-up. The snapshot case reads the previous value before and after each update and checks it did not change. It includes the cost of both reads.

Wall time is `elapsed_ns / operations`, including acknowledgements and host polling. A separate `transfer-probe` run counts Rust allocations and payload copies, excluding warm-up and network encoding.

```bash
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe
cargo run --release --locked -p wings-runtime --example scheduler_transfer -- --trusted target/transfer-probe 32
cargo run --release --locked -p wings-runtime --features transfer-probe \
  --example scheduler_transfer -- --trusted target/transfer-probe 32
```

## Metrics and pending requests

- **Scrape Cost & In-Flight `.ask` Probes (local Apple M3 Pro, release, single bounded runs)**:
  - `scheduler_metrics` (1,000 to 1,000,000 idle actors plus one closed-loop request stream, 3 s with and 3 s without a 1 kHz `metrics()` scraper): scrape p50 `~1.5 µs`, request service p99 `~23 µs` in both windows. The once-per-second exact mailbox scan took up to `~94 ms` at 1,000,000 actors, on the scraper thread only.
  - In a separate `scheduler_asks` run with a 16,384-slot request table, all 16,000 asks completed in each scenario. The sampled peak in the delayed-reply scenario was `5,809` simultaneous pending asks. The earlier 2,047 per-account ceiling is gone (see [Configuration and limits](../applications/limits.md)).

## Admission under overload

Ten owners each receive a burst of 200 jobs. Each admitted `ask` runs 40,000 iterations on its child with a 5 ms timeout. The per-owner window rejects excess jobs before dispatch. A fence at the end of each child queue confirms execution of every delivered job. Drain time starts when all owners have reported their dispatch counts; it is not timeout response latency. A second tenant issues short requests on a separate single-worker scheduler. Columns are medians of five runs.

| Window | On time | Rejected | Timed out | Drain (ms) | Peer p99 (µs) |
|---:|---:|---:|---:|---:|---:|
| 200 | 134 | 0 | 1,866 | 74.23 | 30.2 |
| 24 | 150 | 1,760 | 90 | 8.22 | 20.3 |
| 16 | 148 | 1,840 | 12 | 6.13 | 21.8 |
| 12 | 120 | 1,880 | 0 | 5.08 | 17.0 |

Window 12 avoided timeouts but completed fewer jobs on time. This is a caller policy, not a runtime default. Timeouts do not withdraw delivered work. These short samples do not establish hard CPU isolation.

```bash
target/release/wings build examples/ask-load.wings -o target/ask-load
target/release/examples/scheduler_asks --trusted target/ask-load 2000 24
```
