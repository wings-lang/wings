---
order: 6
---

# Runtime comparison

Two separate probes measure an HTTP counter and 100,000 idle counters on one shared Apple M3 Pro running macOS. Each test starts a fresh process. The runtime order rotates across five rounds, and each column reports its own median. There is no common CPU quota. These results describe the implementations below. For paired Wings and BEAM gates, see the [methodology](method.md), [Linux results](linux.md) and [macOS results](macos.md).

## HTTP/1.1 stateful counter

`oha 1.6.0` sends `POST /inc` with body `[1]` over 16 loopback keep-alive connections. Each server increments one counter and returns `{"reply":N}`. Each round warms up for 1 second, measures for 3 seconds and waits for outstanding requests. Every request returned HTTP 200. Final counts matched the combined warmup and measurement request totals.

| Runtime | RPS | p50 (ms) | p99 (ms) | Idle RSS (MiB) | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|
| Wings | 182,832 | 0.080 | 0.181 | 3.13 | 3.38 |
| Bun | 153,619 | 0.096 | 0.217 | 16.20 | 45.17 |
| Go | 115,661 | 0.108 | 0.590 | 10.44 | 22.50 |
| BEAM | 105,705 | 0.142 | 0.287 | 59.92 | 67.06 |
| Node.js | 81,508 | 0.171 | 0.392 | 54.78 | 82.80 |

Latency includes the HTTP round trip as measured by the client. Idle RSS is read when the server starts listening. Peak RSS is the largest server process sample taken roughly every 10 ms during measurement. Both exclude the load generator.

- **Wings**: release build, `examples/counter.wings`, `wings-runtime serve --http-mode local --workers 1`.
- **Bun 1.4.5**: `Bun.serve`, `request.json()` and `Response.json()`.
- **Go 1.27.2**: `net/http`, `encoding/json` and `sync.Mutex`.
- **BEAM (Erlang/OTP 29)**: `gen_tcp`, `http_bin` and `json`, one process per connection and one counter process.
- **Node.js 24.5.0**: `node:http`, `JSON.parse` and `JSON.stringify`.

## 100,000 idle counters

The probe reads whole-process RSS after creating 100,000 counters, before processing messages. This includes the runtime, indexes and state. It does not measure marginal cost per counter. See the separate Wings [heap delta and wakeup latency measurements](memory.md).

| Runtime | Counter model | Memory isolation | RSS |
|---|---|---|---:|
| Wings | Actor | Private heap | 27.84 MiB |
| Bun | JS object | Shared heap | 25.58 MiB |
| Go | Goroutine + channel | Shared heap | 286.41 MiB |
| BEAM | Erlang process | Private heap | 344.45 MiB |
| Node.js | JS object | Shared heap | 56.48 MiB |

Wings actors and BEAM processes each have a mailbox, independent scheduling and per-entity GC. Idle scalar actors in Wings borrow a stack only when running. Go goroutines have their own stacks, receive requests over channels and share a garbage-collected heap. Bun and Node.js retain plain objects without creating a worker for each one. These objects are not independently scheduled or isolated.

## Reproduction

Install the runtimes and `oha` listed above, plus Python `psutil`. Run from the repository root. The script binds only to ephemeral ports on `127.0.0.1` and prints each round followed by the medians.

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins --example scheduler_sparse
python3 scripts/measure_runtimes.py
```
