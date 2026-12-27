---
order: 6
measured: '2026-12-27'
---

# Runtime comparison

We measured an HTTP counter and 100,000 idle counters separately on a shared Apple M3 Pro running macOS 26.6.2. Each test starts a fresh process. The runtime order rotates across five rounds, and each column reports its own median. There is no common CPU quota. These results describe the implementations below. For paired Wings and BEAM gates, see the [methodology](method.md), [Linux results](linux.md) and [macOS results](macos.md).

## HTTP/1.1 stateful counter

`oha 1.6.0` sends `POST /inc` with body `[1]` over 16 loopback keep-alive connections. Each server increments one counter and returns `{"reply":N}`. Each round warms up for 1 second, measures for 3 seconds and waits for outstanding requests. Every request returned HTTP 200. Final counts matched the combined warmup and measurement request totals.

| Runtime | RPS | p50 (ms) | p99 (ms) | Idle RSS (MiB) | Peak RSS (MiB) |
|---|---:|---:|---:|---:|---:|
| Wings | 226,276 | 0.064 | 0.142 | 3.61 | 3.95 |
| Bun | 151,719 | 0.085 | 0.220 | 16.23 | 44.58 |
| Go | 146,872 | 0.094 | 0.348 | 10.39 | 22.50 |
| BEAM | 124,879 | 0.119 | 0.255 | 59.81 | 67.11 |
| Node.js | 85,166 | 0.164 | 0.348 | 54.69 | 82.91 |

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
| Wings | Actor | Private heap | 28.20 MiB |
| Bun | JS object | Shared heap | 25.70 MiB |
| Go | Goroutine + channel | Shared heap | 286.44 MiB |
| BEAM | Erlang process | Private heap | 344.20 MiB |
| Node.js | JS object | Shared heap | 56.55 MiB |

Wings actors and BEAM processes each have a mailbox, independent scheduling and per-entity GC. Idle scalar actors in Wings borrow a stack only when running. Go goroutines have their own stacks, receive requests over channels and share a garbage-collected heap. Bun and Node.js retain plain objects without creating a worker for each one. These objects are not independently scheduled or isolated.

## Reproduction

Both probes used Wings [e780d08b](https://github.com/wings-lang/wings/tree/e780d08b894afece8f2bbd896d0b393b145f972a), Rust 1.100.1 and Python `psutil 5.9.0`. Install the runtimes and `oha` listed above, then run from the repository root. The script binds only to ephemeral ports on `127.0.0.1` and prints each round followed by the medians.

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins --example scheduler_sparse
python3 scripts/measure_runtimes.py
```
