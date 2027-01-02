---
order: 7
---

# Configuration and limits

The following flags configure `wings-runtime serve`. Actor slots, sockets and request slots have separate limits.

| Flag | Default | Range |
|---|---|---|
| `--workers` | 2 (1 for local HTTP) | 1–16 |
| `--reactors` | workers | entry-instances–workers; equal to workers for local HTTP |
| `--max-connections` | 65,536 | 1–1,048,576 across all HTTP or TCP reactors |
| `--inbound-max-sockets` | 1,024 | 1–65,536 per scheduler for `io.tcp.listen` |
| `--idle-timeout-secs` | 300 | 1–86,400 seconds, HTTP or TCP only |
| `--drain-timeout-secs` | 5 | 1–300 seconds graceful drain after first `SIGINT`/`SIGTERM`, HTTP or TCP only |
| `--http-max-body-bytes` | 65,536 (64 KiB) | 65,536–4,194,304 (4 MiB), HTTP only |
| `--http-max-response-bytes` | 131,072 (128 KiB) | 131,072–4,194,304 (4 MiB), HTTP only |
| `--actors` | 256 | 1–2,097,152 |
| `--messages` | 256 | 1–16,384 |
| `--requests` | 1,024 | 1–16,384 |
| `--entry-instances` | 1 | 1–min(reactors, actors) |
| `--heap-records` | 256 | 1–65,536 |
| `--spawn-heap Actor=count` | unset | 1–65,536 records per actor type |
| `--message-nodes` | 1,024 | 1–262,144 typed nodes per cross-actor message, reply, or `spawn` |
| `--message-bytes` | 65,536 (64 KiB) | 1–4,194,304 (4 MiB) payload bytes per cross-actor message, reply, or `spawn` |

`--spawn-heap LiveView=1024` changes heap capacity only for instances of `LiveView` created by `spawn`. Use the bundle's `process` name, not a route alias. Repeat for distinct types; duplicate and unknown names are rejected. Entry instances still use `--heap-records`. Ordinary heap-using children inherit up to 64 records from their parent or use 64 if it has no heap. An explicit capacity does not raise message, request or byte quotas.

## Value, message, and host I/O limits

Wings separates local value limits, cross-actor message budgets, host I/O frames, and three-level memory quotas (`Process -> Tenant -> Runtime`):

| Layer | Limit | Notes |
|---|---|---|
| Local values | `bytes` / `str` / `json`: `4 MiB` (`json` depth `32`); `map<K, V>`: `65,536` entries / `8 MiB`; heap slots: `1–65,536` | Govern values constructed inside one actor (`local_construct` stage) |
| Cross-actor messages | Default `1,024` typed nodes / `64 KiB` / depth `16`; configurable up to `262,144` nodes / `4 MiB` | Applies to `tell`, `ask`, replies, and parameterized `spawn` (`send` / `receive` stages) |
| Host I/O and ingress | `hostcall` payload: `64 KiB`; JSON-RPC line: `64 KiB`; HTTP body: `64 KiB` (up to `4 MiB`); HTTP response: `128 KiB` (up to `4 MiB`) | Independent of `--message-nodes` and `--message-bytes` (`host_io` stage) |
| Three-level accounts | `Process -> Tenant -> Runtime` bytes, messages, requests, processes | Every growable allocation and transfer buffer is admitted before allocation |

A top-level `map<K, V>` counts as `1 + 2 * entries` typed nodes (one map root plus one key node and one value node per entry). Under the default `1,024`-node budget, a `map<int, int>` carries up to `511` entries (`1,023` nodes); sending `512` entries requires `1,025` nodes and fails with a diagnostic naming the `send` stage, `message_nodes`, requested `1025`, and limit `1024`. Setting `--message-nodes 1025` allows all `512` entries across while keeping `hostcall` payloads capped at `64 KiB`.

A single-value cap is not the actor's usable memory budget. For example, constructing or sending a `4 MiB` byte buffer stays within the `4 MiB` local `value_bytes` cap, yet the actor still needs additional headroom in its `Process` (and parent `Tenant` / `Runtime`) byte accounts for heap slot tables, its coroutine stack, mailbox envelopes, and temporary copy or serialization buffers. If a process byte limit is set to exactly `4 MiB`, constructing a `4 MiB` buffer fails with a `process_bytes` admission error rather than `value_bytes`, and heap-slot exhaustion is reported separately as `heap_slots`.

## Network limits

`--inbound-max-sockets` (`SchedulerConfig::inbound_max_sockets`) counts listeners and accepted sockets together. It neither grants [inbound TCP](hostcall.md) nor changes reactor limits, outbound sockets or asynchronous operation concurrency. Each actor can own up to 16 listeners and 1,024 connections. Base reservations are 2 KiB per listener and 4 KiB per connection, separate from queued writes and OS memory.

With `--host-io io.tcp.listen`, the CLI sizes the shared runtime and tenant ceilings to at least 16 KiB and one message per configured socket, without allocating them upfront. Spawned listener modules have a 16 MiB process ceiling and at most 1,024 messages and requests each, capped by `--messages` and `--requests`. The async driver still defaults to 1,024 simultaneous operations. Subscription setup and writes need request slots; idle subscriptions do not.

The connection limit is an admission ceiling, not reserved capacity. Connection slots grow on demand. Actual capacity depends on the process file descriptor limit, kernel socket memory and the shared tenant and runtime byte budgets. Leave descriptors for listeners, wake pipes, files and outbound sockets. Raising `--max-connections` alone does not increase any of those budgets.

Each reactor stores sockets in pages of up to 1,024 slots. Its first socket reserves a page directory sized for the connection limit. Empty pages return their slot storage except for the first page, which stays available for reuse. The directory retains generation counters. New sockets share the charged table; a readable socket needs a separate resource account with a 2 MiB ceiling, not a 2 MiB allocation. If admission fails the reactor attempts to send `resource_exhausted` (HTTP 503) and closes that socket. [Measure keep-alive capacity](../benchmarks/profiling.md) separately from concurrent request throughput.

JSON-RPC TCP/stdio lines are limited to 64 KiB. HTTP bodies default to 64 KiB and JSON responses default to 128 KiB, both configurable up to 4 MiB via `--http-max-body-bytes` and `--http-max-response-bytes` (buffers expand lazily and shrink back to 8 KiB after each request). Multiple entries have separate state. [Keyed HTTP routing](serve.md) selects an entry per request without multiplying the shared actor, request or connection limits.

Outbound `io.tcp` writes wrap request payloads in owned, read-only segmented `IoBuf` buffers (up to 16 segments) that reuse immutable `SharedBytes` backings instead of copying them into per-job vectors, compacting tiny slices of oversized backings and bounding driver-wide inflight write bytes (16 MiB by default). Plain TCP uses vectored writes (`write_vectored`) across segments; TLS uses bounded 4 KiB chunked writes. Write buffers and inflight write quotas release immediately after the write completes and on timeout, cancellation, disconnect, or actor exit.

## Scheduler limits

One scheduler accepts `SchedulerConfig::capacity` up to `2,097,152` actor slots and a request table of up to `16,384` entries. Each resource account counts bytes up to `256 GiB`, in-flight messages up to `67,108,863`, and processes and requests up to `4,294,967,295`: bytes and messages share one packed atomic word, processes and requests share a second one, and shared runtime and tenant accounts cache byte, message and request credits across 16 shards. Limits above these widths are saturated. The per-actor `Slot`, `FastSlot`, and `SlotPool` (free/live bitmaps + generation array with an upper-level claim summary bitmap) tables are all allocated in 1,024-entry segments on first use, so startup cost is the first segment plus compact segment directories and summary bitmaps (~24 B per 1,024 configured slots), not full preallocated tables. Each worker can hold at most `16,384` suspended tasks (one coroutine stack each). Timers and monitors are capped per scheduler by `SchedulerConfig::max_timers` / `max_monitors` (`1,024` each by default, configurable for large fleets). The owning process’s message quota bounds its mailbox. The host reply table and each nonempty `RequestHub` shard start with at most 64 slots. Later segments are admitted in groups of 64, charging the exact length of the final segment. Segments live until table teardown. Failed growth leaves the free bit available.
