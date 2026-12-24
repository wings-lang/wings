---
order: 4
---

# Memory and actor density

Local Apple M3 Pro, release, two workers, medians of five runs. Heap deltas use `WingsAllocator` usable bytes, not RSS or quota reservations.

## Idle scalar actors

| Scalar actors | Cold B/actor | After 10 rounds, B/actor | Spawn ns/actor |
|---|---:|---:|---:|
| 100,000 | 244 | 337 | 157 |
| 1,000,000 | 244 | Not measured | 160 |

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
| 0% | 47,090 | 244 | 14.73 | N/A | N/A |
| 1% | 47,090 | 245 | 15.05 | 32.2 | 34.5 |
| 10% | 47,090 | 252 | 15.41 | 12.1 | 13.8 |
| 100% | 47,090 | 324 | 18.98 | 12.3 | 15.0 |

Under the same limits the control with prepaid prefetch admitted and woke 29,952 actors. On-demand prefetch and deferred queue allocation increased capacity by 57.2%. Queue controls remain resident after first delivery: after ten full rounds on 100,000 actors, each used 337 B versus 309 B in the control.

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

## Long-running applications

**TODO:** Run [Rooms](../examples/rooms.md) and [Agent](../examples/agent.md) for 30 minutes, then 2 and 8 hours. Keep the same runtime process throughout each steady-load test. After warmup, sample allocator bytes, process memory, live actors, connections, active requests and queued messages every minute. Compare successive drain points at the same live workload to detect retained memory. Test repeated restarts separately so process exit cannot hide growth.

## Cross-actor transfer and local maps

`scheduler_transfer` runs one warm-up round and 32 measured rounds. Each fan-out waits for all 1,000 recipients to acknowledge. The local `map` case updates 128 keys 1,000 times per round.

| Workload | Wall µs/op | Allocations/op | Allocated B/op | Copied B/op |
|---|---:|---:|---:|---:|
| Scalar control | 0.857 | 0.25 | 206 | 0 |
| `bytes`, 64 KiB | 0.982 | 0.38 | 210 | 0 |
| `str`, 64 KiB | 0.942 | 0.38 | 210 | 0 |
| `json`, 10 B | 0.937 | 0.26 | 207 | 0 |
| `json`, 32,770 B | 0.959 | 0.33 | 209 | 0 |
| `[int]`, iterate 32 elements | 1.119 | 1.26 | 221 | 0 |
| Local `map` update | 0.274 | 2.12 | 851 | 0 |
| `map` update with snapshot reads | 0.361 | 2.25 | 907 | 0 |

The same canonical JSON document is sent repeatedly. The first promotion to immutable shared storage occurs during warm-up. The snapshot case reads the previous value before and after each update and checks it did not change. It includes the cost of both reads.

Boxed envelope payloads recycle raw allocations through 64-entry per-thread caches backed by bounded global pools (1,024 entries for single-shared bytes and shared int lists, 512 for byte/list payloads, 256 for combined payloads). Payload contents are dropped in place before caching, so `Arc` handles and quota reservations are released immediately and only allocation storage is retained. Single-shared `bytes`, `str` and `json` transfers now stay within about 4 B/op of the scalar control; the remaining `[int]` delta is not boxed payload storage.

Wall time is `elapsed_ns / operations`, including acknowledgements and host polling. A separate `transfer-probe` run counts Rust allocations, payload copies and heap-slot probe counters, excluding warm-up and network encoding. The probe-enabled run requires building both the compiler and runtime with `transfer-probe` and rebuilding the native module with that compiler: the compiler feature emits inline donor-reuse counter updates into the module, while the runtime feature aggregates the counters. `gc_count` / `gc_p99_upper_ns` are scheduler `gc_pause` histogram samples, one per managed GC entry (including minor attempts that reclaim nothing or exit early). `slot_gc_count` / `slot_gc_minor_count` / `slot_gc_full_count` and the slot live/reclaimed totals come from the heap slot probe, which records every completed heap collection: a minor attempt that reclaims nothing and falls through to a full collection records one minor plus one full entry, and collections outside managed GC entries (such as idle-actor hibernation) also count, so `slot_gc_count` can exceed `gc_count`. Use slot counters for slot-level GC work and `gc_count` for scheduler-visible managed pauses.

```bash
cargo build --release --locked -p wings-compiler --bin wings
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe
cargo run --release --locked -p wings-runtime --example scheduler_transfer -- --trusted target/transfer-probe 32
cargo build --release --locked -p wings-compiler --bin wings --features transfer-probe
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe-probe
cargo run --release --locked -p wings-runtime --features transfer-probe \
  --example scheduler_transfer -- --trusted target/transfer-probe-probe 32
```

## Metrics and pending requests

- **Scrape Cost & In-Flight `.ask` Probes (local Apple M3 Pro, release, single bounded runs)**:
  - `scheduler_metrics` (1,000 to 1,000,000 idle actors plus one closed-loop request stream, 3 s with and 3 s without a 1 kHz `metrics()` scraper): scrape p50 `~1.5 µs`, request service p99 `~23 µs` in both windows. The once-per-second exact mailbox scan took up to `~94 ms` at 1,000,000 actors, on the scraper thread only.
  - In a separate `scheduler_asks` run with a 16,384-slot request table, all 16,000 asks completed in each scenario. The sampled peak in the delayed-reply scenario was `5,809` simultaneous pending asks. The earlier 2,047 per-account ceiling is gone (see [Configuration and limits](../applications/limits.md)).

The 94 ms observation measures the scraper, not `drain()` latency. When `drain()` needs an exact count, it checks only live slots whose mailboxes have been activated. Report how many actors have received messages when comparing drain times.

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
