---
order: 6
---

# Runtime comparison

This page compares **Wings VM**, **BEAM (Erlang/OTP)**, **Go**, **Node.js**, and **Bun** across execution models, garbage collection, throughput, latency, and stateful entity density, and records a local single-machine probe across all five runtimes.

> [!NOTE]
> Only the four Wings vs. BEAM workloads are gated in dual-platform CI (see [Benchmark methodology](method.md), [Linux results](linux.md), and [macOS results](macos.md)). The Go, Node.js, and Bun numbers below come from a local loopback probe for architectural analysis and are not release gates.

## Runtime architecture and memory model

| Dimension | Wings VM | BEAM (Erlang/OTP) | Go | Node.js (V8) | Bun (JavaScriptCore) |
|---|---|---|---|---|---|
| **Execution** | LLVM AOT native code + Rust runtime | Bytecode + BeamAsm JIT | AOT native code | V8 tiered JIT | JSC tiered JIT + Zig native modules |
| **Concurrency & isolation** | M:N preemptive actors (safepoints + atomic budget), pooled stacks, no shared mutable state | M:N preemptive processes (reduction counting), strict isolation, no shared mutable state | M:N preemptive goroutines, shared heap + channels/locks | Single-threaded event loop (libuv); multi-core via workers/processes | Single-threaded event loop (Zig); multi-core via workers/processes |
| **GC scope** | Per-actor precise non-moving GC; no global pauses | Per-process generational copying GC; no global pauses | Global concurrent tri-color GC; scanning & barriers share CPU on large heaps | Per-isolate global generational GC; full-GC tail spikes on large heaps | Per-VM global concurrent GC; typically tighter than V8, still whole-process heap |
| **Idle baseline RSS** | Very low (`~3 MiB`) | Moderate-high (`~60–70 MiB`) | Low (`~10–15 MiB`) | High (`~45–55 MiB`) | Moderate-low (`~15–25 MiB`) |
| **100k stateful entities** | Very low (`~515–560 B` idle scalar actor, no resident stack) | Low (`~2.5–3.1 KiB` per process) | Moderate (`2 KiB` resident initial stack, `~2.8 KiB` total per goroutine) | Plain JS objects `~575 B` (no isolation); workers cost tens of MiB each | Plain JS objects `~240 B` (no isolation); workers cost tens of MiB each |
| **Memory quotas** | `VM -> Tenant -> Process` 3-level upfront admission & full refund on exit | Per-process `max_heap_size`; no native 3-level ledger | Process-wide `GOMEMLIMIT`; no per-tenant/entity hard admission | Isolate-wide `--max-old-space-size` | Process-wide cap; no per-tenant quotas |

## Local HTTP/1.1 stateful counter probe

**Setup**: Local macOS Apple Silicon loopback (`127.0.0.1`), `oha 1.6.0`. 16 concurrent HTTP/1.1 keep-alive connections send `POST /inc` with body `[1]`; each server serially increments its counter and replies `{"reply":N}`. Each runtime gets 1s warmup and 3s measurement with 100% HTTP 200 responses.

- **Wings**: `wings-vm serve --http-mode local --workers 1` (release build, `examples/counter.wings`).
- **Bun**: `1.4.5`, `Bun.serve` with `req.json()`.
- **Go**: `1.27.2`, standard `net/http`, `encoding/json`, and `sync.Mutex`.
- **Node.js**: `v24.5.0`, `node:http` with `JSON.parse`.
- **BEAM**: `Erlang/OTP 29`, one stateful process + minimal `gen_tcp` HTTP/1.1 parser (no Cowboy overhead).

| Runtime | Throughput (RPS) | Latency p50 | Latency p99 | Idle RSS | Peak RSS |
|---|---:|---:|---:|---:|---:|
| **Wings** (`local`, 1 worker) | **155,858/s** | **0.092 ms** | **0.239 ms** | **3.23 MiB** | **3.38 MiB** |
| **Bun** (`1.4.5`) | 136,409/s | 0.106 ms | 0.264 ms | 17.39 MiB | 43.25 MiB |
| **Go** (`1.27.2`) | 111,993/s | 0.107 ms | 0.701 ms | 10.88 MiB | 23.17 MiB |
| **Node.js** (`v24.5.0`) | 88,272/s | 0.155 ms | 0.381 ms | 48.20 MiB | 96.58 MiB |
| **BEAM** (`OTP 29`) | 69,651/s | 0.221 ms | 0.459 ms | 67.28 MiB | 163.59 MiB |

Under sustained `155k RPS`, Wings' RSS grew by only `0.15 MiB` over idle (`3.23 -> 3.38 MiB`), reflecting fixed-slot connection indexing, borrowed-slice JSON decoding, and bounded per-actor heaps. All four comparison runtimes expanded their heaps and per-request buffers significantly under load.

## Local 100k stateful entities memory probe

**Setup**: Same Apple Silicon machine, `100,000` resident counter states, measuring whole-process RSS after stabilization.

| Runtime & model | Isolation & scheduling | Whole-process RSS | Per-entity overhead |
|---|---|---:|---:|
| **Wings** (`scheduler_sparse`, 100k actors) | Yes (mailbox, per-actor GC, preemption) | **55.47 MiB** | **~515 B** (heap delta, `~209 ns/actor` spawn) |
| **Go** (100k goroutines + channels) | Partial (own stack, shared heap) | 279.00 MiB | ~2.8 KiB (resident initial stack) |
| **BEAM** (100k Erlang processes) | Yes (mailbox, per-process GC, preemption) | 310.75 MiB | ~3.1 KiB |
| *Bun* (100k plain JS objects, baseline) | *No (shared single-threaded heap)* | *23.64 MiB* | *~240 B* |
| *Node.js* (100k plain JS objects, baseline) | *No (shared single-threaded heap)* | *56.25 MiB* | *~575 B* |

Among models with independent schedulable units, Wings uses roughly `1/5` the RSS of Go goroutines and `1/5.6` that of BEAM processes because idle actors hold no resident call stack and borrow stacks from a reusable pool only while running (see [Memory and actor density](memory.md) for 1M-actor and post-activation measurements). Plain JS objects in Node.js or Bun use less memory per entry, but live in one shared heap without failure isolation, preemption, or per-entity GC.

## Tradeoffs and boundaries

- **vs. BEAM**: Wings shares the isolated-actor, per-entity GC, preemptive scheduling, and supervision model, while delivering lower tail latency (`hot-queue` p99 `4.39 µs` vs. `9.73 µs`), `0.28–0.43×` process-tree PSS, and `~36×` CPU-bound completion rate in Linux hard-quota CI (see [Linux results](linux.md)). BEAM remains far more mature in distributed clustering, hot code upgrades, and library ecosystem.
- **vs. Go**: Go excels at stateless APIs, rich third-party I/O ecosystems, and workloads that benefit from zero-copy shared mutable memory. Wings trades shared memory for failure isolation, absence of global GC pauses, high isolated-actor density, and 3-level upfront memory admission.
- **vs. Node.js / Bun**: Node.js and Bun excel at I/O orchestration, JSON/web ecosystems, and rapid iteration, with Bun offering faster startup and native HTTP throughput than Node.js. Under mixed CPU-bound and latency-sensitive traffic, multi-core high-density stateful workloads, or strict per-tenant memory caps, a single-threaded event loop risks head-of-line blocking and multi-process scaling multiplies baseline RSS.
