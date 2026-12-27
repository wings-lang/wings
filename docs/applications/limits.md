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
| `--actors` | 256 | 1–2,097,152 |
| `--messages` | 256 | 1–16,384 |
| `--requests` | 1,024 | 1–16,384 |
| `--entry-instances` | 1 | 1–min(reactors, actors) |
| `--heap-records` | 256 | 1–1,024 |
| `--spawn-heap Actor=count` | unset | 1–1,024 records per actor type |

`--spawn-heap LiveView=1024` changes heap capacity only for instances of `LiveView` created by `spawn`. Use the bundle's `process` name, not a route alias. Repeat for distinct types; duplicate and unknown names are rejected. Entry instances still use `--heap-records`. Ordinary heap-using children inherit up to 64 records from their parent or use 64 if it has no heap. An explicit capacity does not raise message, request or byte quotas.

## Network limits

`--inbound-max-sockets` (`SchedulerConfig::inbound_max_sockets`) counts listeners and accepted sockets together. It neither grants [inbound TCP](hostcall.md) nor changes reactor limits, outbound sockets or asynchronous operation concurrency. Each actor can own up to 16 listeners and 1,024 connections. Base reservations are 2 KiB per listener and 4 KiB per connection, separate from queued writes and OS memory.

With `--host-io io.tcp.listen`, the CLI sizes the shared runtime and tenant ceilings to at least 16 KiB and one message per configured socket, without allocating them upfront. Spawned listener modules have a 16 MiB process ceiling and at most 1,024 messages and requests each, capped by `--messages` and `--requests`. The async driver still defaults to 1,024 simultaneous operations. Subscription setup and writes need request slots; idle subscriptions do not.

The connection limit is an admission ceiling, not reserved capacity. Connection slots grow on demand. Actual capacity depends on the process file descriptor limit, kernel socket memory and the shared tenant and runtime byte budgets. Leave descriptors for listeners, wake pipes, files and outbound sockets. Raising `--max-connections` alone does not increase any of those budgets.

Each reactor stores sockets in pages of up to 1,024 slots. Its first socket reserves a page directory sized for the connection limit. Empty pages return their slot storage except for the first page, which stays available for reuse. The directory retains generation counters. New sockets share the charged table; a readable socket needs a separate resource account with a 2 MiB ceiling, not a 2 MiB allocation. If admission fails the reactor attempts to send `resource_exhausted` (HTTP 503) and closes that socket. [Measure keep-alive capacity](../benchmarks/profiling.md) separately from concurrent request throughput.

HTTP bodies and JSON lines are limited to 64 KiB. Multiple entries have separate state. [Keyed HTTP routing](serve.md) selects an entry per request without multiplying the shared actor, request or connection limits.

## Scheduler limits

One scheduler accepts `SchedulerConfig::capacity` up to `2,097,152` actor slots and a request table of up to `16,384` entries. Each resource account counts bytes up to `256 GiB`, in-flight messages up to `67,108,863`, and processes and requests up to `4,294,967,295`: bytes and messages share one packed atomic word, processes and requests share a second one, and shared runtime and tenant accounts cache byte, message and request credits across 16 shards. Limits above these widths are saturated. The per-actor `Slot`, `FastSlot`, and `SlotPool` (free/live bitmaps + generation array with an upper-level claim summary bitmap) tables are all allocated in 1,024-entry segments on first use, so startup cost is the first segment plus compact segment directories and summary bitmaps (~24 B per 1,024 configured slots), not full preallocated tables. Each worker can hold at most `16,384` suspended tasks (one coroutine stack each). Timers and monitors are capped per scheduler by `SchedulerConfig::max_timers` / `max_monitors` (`1,024` each by default, configurable for large fleets). The owning process’s message quota bounds its mailbox. The host reply table and each nonempty `RequestHub` shard start with at most 64 slots. Later segments are admitted in groups of 64, charging the exact length of the final segment. Segments live until table teardown. Failed growth leaves the free bit available.
