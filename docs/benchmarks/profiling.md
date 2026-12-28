---
order: 5
---

# Performance analysis

## Wings read and write microbenchmarks

Two long-running release builds of Wings Runtime on a shared Apple M3 Pro received identical requests over stdio. The baseline is Wings without the Map lookup and traversal changes, JSON access optimizations, or fusion of consecutive joins and appends. Times include stdio and dispatch, in microseconds per request.

| Operation | Baseline (µs) | Optimized (µs) | Speedup |
|---|---:|---:|---:|
| Integer Map hit with fallback | 15.782 | 10.216 | 1.54× |
| Full Map traversal | 10.028 | 9.406 | 1.07× |
| Repeated read of last JSON field | 362.449 | 79.275 | 4.45× |
| Sequential JSON array reads | 78.461 | 29.615 | 2.65× |
| Join eight 256 B buffers | 48.167 | 19.661 | 2.48× |
| Append eight integers to a JSON array | 110.850 | 40.371 | 2.56× |

The first four cases use 128 entries and perform 128 reads or one full traversal per request. The last two repeat each group 32 times per request. Each runtime warmed up for 24 requests per case, followed by 11 pairs of 128 requests in alternating order. Every reply was checked. Each column reports its own median, with speedup computed as baseline time divided by optimized time within each pair.

## Throughput modes

For the same counter artifact, run `scheduler_throughput [--observe-locks] --trusted ARTIFACT WORKERS ACTORS PER_ACTOR REPS PRODUCERS [MODE]`. Hold `PRODUCERS` fixed when comparing worker counts. Keep `ACTORS × PER_ACTOR` below `2^22`. Passing `--observe-locks` attaches per-worker mutex wait/hold phases, worker CPU time, and `FastSlot`/mailbox spin contention statistics. The probe times one-way `set` traffic through the final `get` replies, checks the completion count and verifies that all charges are refunded.

- `burst` (default) fills one assigned actor at a time. `round-robin` rotates through the actors assigned to each producer.
- `shared` splits each actor's messages across producers. Set `ACTORS=1` to isolate contention on one mailbox.
- `batched` uses the same producer shares but sends up to eight rows per call, retrying only the unaccepted suffix. Compare with `shared` using one actor; with multiple actors the traversal order differs.
- `mixed` adds synchronous `get` requests to a separate actor during round-robin production, spacing request starts at least 50 µs apart. `heartbeat_p99_ns` pools samples across repetitions, excludes the drain period and is `null` without samples. This is a contention probe, not the paired fairness benchmark.

`send_per_second_median` stops timing when the producers finish, while `messages_per_second_median` includes draining and the final replies. A gap indicates work left after production. `migrations_median` counts worker changes across the counter actors, including the final reads but excluding the heartbeat actor. Each field takes its own median across repetitions.

## Worker count under mixed traffic

Shared Apple M3 Pro (6 performance and 6 efficiency cores), release, four producers, 256 actors, 2,000 `set` messages per actor. Medians of five runs of 15 repetitions without lock observation. Completion throughput includes drain; heartbeats are sampled only during production.

| Workers | Sent (M/s) | Completed (M/s) | Heartbeat p99 (µs) | Migrations |
|---:|---:|---:|---:|---:|
| 1 | 94.82 | 15.99 | 4.3 | 0 |
| 2 | 58.99 | 25.72 | 3.1 | 610 |
| 4 | 42.34 | 35.24 | 3.4 | 3,946 |
| 8 | 35.39 | 32.19 | 3.1 | 270 |

Completion throughput peaks at four workers. Five separate single-repetition `--observe-locks` runs gave medians of 0 and 17 contended mailbox reservations, 0 and 0.086 ms of cumulative wait, and 63.5 and 86.0 ms total worker CPU for four and eight workers respectively. With four producers sharing one mailbox and four workers, contention rose to 9,204 reservations and 101.7 ms of wait. Uninstrumented throughput was 15.38 million messages/s. Thread waits can overlap.

### Multi-worker scaling diagnosis

The measurements do not point to scheduler mutexes or mailbox locks as the bottleneck (`--observe-locks` shows only `1–8` global `claim` acquisitions, `0` `FastSlot` contentions, and `0.001%` mailbox contention). Cross-checks show throughput scales monotonically up to 8 workers whenever supply matches or exceeds drain (`producers == workers` reaches `35.6M/s`, fixed `producers=8` reaches `38.8M/s`, and `burst` with `p=4` climbs from `25.2M/s` at 4 workers to `29.3M/s` at 8 workers), whereas even without core oversubscription (`p=2` on 12 cores), `round-robin` drops from `25.2M/s` at 2 workers to `8.0M/s` at 4 workers. The primary driver of the `round-robin` drop is `workers > producers` causing frequent `0 <-> 1` empty-mailbox transitions across 256 actors, compounded by zero-spin immediate parking on overflow workers (`index >= 4`), which pulls producer threads into frequent `push_and_wake` and `unpark` syscalls. In local alternating A/B runs, spreading homes across all eight workers, lowering the steal threshold or spinning overflow workers still reduced local throughput.

**TODO: Repeat on dedicated cores.** Sweep 1, 2, 4, 8 and, where available, 16 workers with `taskset`-pinned cores across both 4 and 8 producers (`round-robin`, `burst`, `batched`, and `scheduler_asks`), plus separate `--observe-locks` runs for worker CPU and wake overhead, before changing scheduler defaults.

```bash
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --trusted target/counter 4 256 2000 15 4 mixed
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --trusted target/counter 8 256 2000 15 4 mixed
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --trusted target/counter 4 1 512000 15 4 shared
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --observe-locks --trusted target/counter 4 1 512000 1 4 shared
```

## HTTP keep-alive capacity

Build a standalone Counter with `wings build-exe examples/counter.wings --listen http -o target/counter-http`. On a dedicated Linux machine with cgroup v2, start small and increase `--connections` only after checking memory and descriptor headroom. For example:

```sh
sudo systemd-run --quiet --wait --pipe --collect -p "User=$(id -un)" \
  -p PrivateNetwork=yes -p MemoryMax=12G -p LimitNOFILE=1048576 \
  -p LimitCORE=0 -p LimitCPU=360 -p RuntimeMaxSec=600 \
  python3 "$PWD/scripts/measure_keepalive.py" "$PWD/target/counter-http" \
  --connections 10000 --idle 32 --workers 1
```

The probe binds separate loopback source addresses, checks one HTTP request per socket, expects HTTP 503 at the connection limit and reuses the same sockets after the idle interval. It checks admission after releasing one slot and waits for the server descriptor count to recover. `server_rss_kib` covers the server process only. The cgroup includes the client and kernel charges as well. `serial_get` samples 4,096 sequential round trips on up to 64 sockets; it does not measure concurrent throughput. The probe allows up to 1,000,000 connections. Both processes need at least `connections + 128` descriptors each and the system must accommodate both ends of every socket. Keep the opening and reuse passes within the [idle timeout](../applications/limits.md).

To measure concurrent traffic on those same sockets, compile `cc -std=c11 -O3 scripts/keepalive_load.c -o target/keepalive-load` and append `--load-client "$PWD/target/keepalive-load"` to the probe command. After `serial_get`, the client runs 64 closed-loop lanes on 64 fixed sockets, then rotates the lanes across the first 4,096 sockets if available. With at least 8,192 sockets it repeats the rotation on the last 4,096. Each lane sends `POST /get` only after verifying the complete previous response. Each pool gets a 1-second warmup and a 5-second sample.

`concurrent_get` reports the zero-based pool offset (`first`), QPS including the final drain, CPU microseconds per completed request for each process, and p99 and p99.9 round trips in microseconds (last bucket: 1 second or more). Compare the two rotations to check whether connection age affects the result. Match `tcp_ehash_entries` across runs: on Linux a negative value indicates a shared TCP socket hash table. The probe reads this setting when available but does not change it.

`--connections` sets the number of open sockets, not the request concurrency. The remaining sockets stay idle during each sample. Allow time for the samples and memory for the extra client process. The probe then checks the Counter state on every original socket.

## Optimization Discipline

Aggressive throughput or memory optimizations (superblock check coalescing, fiber reuse, lock-free mailbox batching, buffer pooling, compact object layouts, or future generational/compacting GC) must follow three rules:

1. **Never Trade Away Safety Boundaries**: Mandatory safepoints, native stack bounds checks, and 3-level resource admission must never be disabled to inflate benchmark numbers.
2. **Attribute Before Changing**: Optional `--observe-locks` reports scheduler mutex wait/hold by phase, worker-thread CPU, and FastSlot/mailbox spin contention (contended acquisitions, failed attempts, yields, and wait time), with configurable power-of-two timing sampling (`SchedulerConfig::lock_statistics_sample_stride`) to keep timing overhead bounded. It preserves direct and batch fast paths. Treat observed runs as diagnostic evidence only, not performance acceptance.
3. **Paired A/B Validation & Decisive Rollback**: Evaluate each candidate across 5 alternating paired runs measuring throughput, p99/p999, rejections, and platform memory (Linux RSS/PSS, macOS RSS/physical footprint); revert any change that adds complexity without durable gains.

## Tail-Attribution Observer Modes

The open-loop report retains the 50 slowest requests with sequence, actor, admission/observation offsets, pending depth, and previous arrival gap, plus a bounded ordinary sample. Trace-buffer flush intervals are associated with those request lifetimes; overlap means a synchronous flush happened while the request was outstanding, not that the flush caused its latency. `flushes_truncated` and per-request `trace_flush_overlap_count` preserve that limitation.

Additional observers are opt-in so their costs can be A/B tested rather than silently included in acceptance runs:

- `--disable-memory-sampler` skips probe construction, preflight, and memory snapshots. The run reports zero samples and `all_samples_complete: null`; median footprints are `null`, `memory_acceptance_enabled` and `memory_gate_applicable` are `false`, `memory_gate_passed` is `false`, and the combined dual gate cannot pass. This mode is for observer-overhead A/Bs, not memory acceptance. When sampling is enabled, zero or incomplete samples also fail the memory gate. `--disable-fine-throttle-sampler` disables only the roughly 10 ms `cpu.stat` reader; coarse per-second cgroup readings remain when a quota is configured.
- `--thread-schedstat` samples up to 64 child TIDs on Linux and writes bounded full intervals/TID rows to `*.schedstat.json` with a SHA-256 digest. Request association uses whole sampling intervals overlapping the request lifetime. The interval end is read after the procfs reads, while each TID delta spans its own previous-read/current-read pair; boundary skew is therefore possible. It does not provide exact wakeup-to-claim latency or identify which TID executed a particular request; BEAM reports TID totals only because a common clock mapping is not established. Thread truncation, sampler errors, join timeouts, and missing task roots remain explicit in the artifact.
- `--request-trace-targets a,b,c` or `--request-trace-stride N` enables the Wings-only selected-request ring after setup. Labels are the workload's positive request sequence argument and are selected before sending. At most 64 requests retain 24 phase events each (admission/selection, mailbox/ready, pop, slice, reply publication, and driver observation), including slot/generation, recording TID, worker, and CLOCK_MONOTONIC timestamp. `admission` is the send-path selection point after reply-slot and envelope admission, not the earliest driver timestamp. Full events go to `*.request-trace.json` with a SHA-256 digest, while retained slow/ordinary requests receive bounded phase durations; multi-slice metrics explicitly use the first pop/slice start and the final slice end. `requests_truncated` and `events_dropped` expose lost selection or events; `complete` checks only the admission, mailbox-publication, reply-publication, and observation boundaries, not every optional phase. These runs are diagnostic only and cannot prove the paired performance gate.

The manual benchmark workflow exposes the same switches and uploads the JSON reports and bounded detailed artifacts. Schedstat and request-phase boundaries narrow the interval under study; neither turns whole-cgroup throttling or a sampling-interval counter into proof that a particular worker or runtime thread was stopped.

The paired workloads do not isolate the cost of many outstanding actor `.ask` requests; `scheduler_asks` (up to 16,000 pending asks, with lifecycle and timeout-lag histograms) is the only probe for it and is not a paired comparison. Request shards keep O(1) counts and a deadline index, so a scan is no longer a suspect; profile before changing them.

## Mixed HTTP+CPU and per-thread sampling

Build `wings` and `wings-runtime` in release mode. Keep one `/inc` counter. Use one CPU client and actor for isolation, then keep a larger actor and client count fixed while varying workers. Each client targets `/workers/<id>/cpu` in `examples/mixed-http.wings`.

```bash
python3 scripts/measure_mixed_http.py --runtimes wings --workers 2 --cpu-iters 500000 --warmup-seconds 2
python3 scripts/measure_mixed_http.py --runtimes wings --sweep-workers 1 2 4 8 \
  --cpu-actors 16 --cpu-clients 16 --cpu-iters 500000 --rate 5000 --warmup-seconds 2
python3 scripts/measure_mixed_http.py --runtimes wings go beam bun node --workers 2 \
  --cpu-iters 500000 --rate 5000 --warmup-seconds 2 --cpu-quota 200%
```

The short-request process and CPU clients run an independent warmup (`--warmup-seconds`) before one aligned monotonic measurement window. Check counter replies, CPU mismatches, errors, rejections, timeouts, missed sends, late completions and dispatch lag before interpreting p99/p99.9 or speedup. Latencies start at dispatch. `--cpu-only` omits `/inc`. `--server-cpus` and `--client-cpus` pin server and client affinity on Linux, and `--cpu-quota` wraps every runtime under the same Linux `systemd-run` `CPUQuota=` cgroup limit. The report groups results in `by_class` into `single_instance` (Bun, Node.js) and `multi_worker` (Wings, Go, BEAM); without `--cpu-quota`, `GOMAXPROCS` and `+S` only control worker counts rather than hard CPU quotas. `scripts/measure_thread_cpu.py` identifies Linux threads by TID; macOS `ps -M` row deltas are approximate and can be misattributed if thread order changes.

In local Apple Silicon release probes (not hard-quota bare-metal acceptance): pure CPU scaling across 16 actors/clients (500,000 iters) reached `5.68×` at 4 workers and `7.06×` at 8 workers vs. 1 worker; mixed `/inc` isolation at 2 workers and 5,000 req/s measured p99 `0.285 ms` and p99.9 `0.363 ms` (`863.6` CPU completions/s, zero errors/rejections/mismatches), compared with Go (`p=2`: p99 `0.400 ms`, p99.9 `1.158 ms`), BEAM (`+S=2`: p99 `0.308 ms`, p99.9 `0.503 ms`), and single-instance Bun/Node.js (`2.574 ms` / `1.427 ms` p99).

## Streaming delivery

`cargo test -p wings-runtime --lib slow_readers_isolate -- --nocapture` writes until each slow reader causes backpressure, then checks 128 transfers on a healthy connection. In one local debug run, healthy p99 was 55.6, 55.4, 82.7 and 75.7 µs with 0, 1, 4 and 8 slow readers. Observed backlog peaked at 57,864 B per socket against a 65,536 B limit. Draining eight readers sequentially took 13.8 ms. All nine reconnects succeeded and closing restored socket permits and resource balances. This measures loopback TCP, not end-to-end SSE or WebSocket latency.

```bash
python3 scripts/verify_ws.py
python3 scripts/verify_ws.py --shards 20 --conns-per-shard 500 --inbound-max-sockets 10100
python3 scripts/verify_http_sse.py
python3 scripts/verify_http_sse.py --shards 20 --conns-per-shard 500 \
  --slow-clients 0 --messages 3 --inbound-max-sockets 10100 --reconnect-rounds 2
```

Each shard owns one loopback listener. Budget one descriptor per client and enough [inbound sockets](../applications/limits.md) for all listeners and clients. SSE measures the initial comment separately from complete sequenced events and breaks out RPC dispatch (`rpc_dispatch_*`), first-byte (`first_byte_*`), client drain wall time (`drain_wall_*`), and client read CPU (`client_read_cpu_ms`). It checks missing, duplicate, malformed and reordered messages, reports delayed readers separately, checks disconnects in batches (`--close-batch`), supports multi-round reconnect verification (`--reconnect-rounds`), and can reuse bounded client source ports across shards (`--source-port-base`) to avoid ephemeral-port exhaustion at 50k connections. RSS includes the server's allocator and runtime; the 4 KiB connection reservation is not RSS. A delayed reader need not fill the kernel buffer; the runtime slow-reader test separately forces write backpressure and checks autonomous drainage.

`verify_ws.py` covers split/coalesced frames, close, and reconnect, and accepts `--shards` / `--conns-per-shard` to measure steady-state sharded echo capacity, echo p99, slow-client drain, and reconnect rate over `examples/ws-echo-server.wings` (fixed-handshake echo probe only, not a full RFC 6455 server). After moving buffered-read draining into a synchronous helper (`run_subscribe_loop` `Future` reduced from `4,592 B` to `536 B`) and offloading `OP_READ` / `OP_WAIT_CLOSE` buffered-read state from `ConnEntry` into an on-demand `ReadAux` released once subscribed, local Apple M3 Pro release runs across 1k, 10k, and 50k SSE/WS connections measured `~1.74–1.84 KiB/conn` `WingsAllocator` usable-heap deltas (50k SSE `1,801.5 B/conn`, 50k WS `1,737.0 B/conn`) and `~1.76–2.03 KiB/conn` RSS deltas (down from `~6.60–6.70 KiB/conn` heap and `~6.78–7.03 KiB/conn` RSS originally), with zero errors and full disconnect cleanup (`after_disconnect_subs == 0` / `after_disconnect_open == 0`). Breakdown runs at 50k SSE show `~0.2 ms` RPC dispatch and `~142 ms` for all 50,000 server writes on 4 workers (`~351k writes/s`; `~300 ms` on 2 workers), with local multi-message tail latency dominated by macOS `lo0` loopback kernel `Send-Q` congestion and fragmented single-thread client `kevent` draining.
