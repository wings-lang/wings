---
order: 6
---

# Risks & Roadmap

## Evolution Policy

Wings is in its `0.0.x` early stage with **zero legacy compatibility baggage**: language syntax, built-ins, IR instructions, the managed C ABI, artifact manifests, and Rust APIs may undergo direct breaking changes to converge rapidly on architectural clarity and performance targets. During `0.0.x`, `SCALAR_ABI_VERSION` is incremented strictly as an internal mismatch guard for compiled artifacts; formal managed C ABI stabilization and resetting the ABI version to `v1` are deferred to `0.1.0`.

## Developer Preview Plan (M4)

[Wings Rooms](examples/rooms.md) covers isolation and routing in `0.0.5` and session lifecycle and entry restart in `0.0.6`. The [AI agent session orchestrator](examples/agent.md) exercises asynchronous I/O in `0.0.7` and state recovery in `0.0.8`. These source milestones do not imply publication to crates.io.

| Target version | Focus | Acceptance criteria |
|---|---|---|
| `0.0.5` | First application (implemented) | HTTP smoke tests cover creating, joining and leaving rooms, listing members, and isolating state between rooms. |
| `0.0.6` | Application reliability (implemented) | Reconnecting clients reach their original live room by ID. Idle rooms release actor slots, full mailboxes return HTTP 503, and `/readyz` reflects bounded entry restarts. |
| `0.0.7` | Asynchronous external I/O (implemented) | The AI agent calls a real HTTP service through an asynchronous host capability, encodes and decodes JSON, correlates replies with requests, and handles timeouts and cancellation. |
| `0.0.8` | State recovery (implemented) | Reopening an agent session after a process restart restores its snapshot and subsequent events. Retrying a completed request ID does not repeat the operation. |
| `0.0.9` | Application testing and deployment (implemented) | Both applications run behind a [loopback gateway](applications/gateway.md) with log lookup by request ID and repeatable end-to-end and concurrent workload tests. |
| `0.0.10` | Developer preview (implemented in source) | [Rooms](examples/rooms.md) and [Agent](examples/agent.md) run as standalone executables. Rooms includes repeatable HTTP comparisons for entry calls, routed calls, the gateway and a Node reference. |

Each project must include instructions to build and run it independently and end-to-end tests covering its main workflow and at least one failure recovery scenario.

## MVP Technical Slices (1–7)

Slices 1–6 cover compiler and runtime functionality. Slice 7 covers performance and memory on both platforms. These technical gates are separate from the application requirements for the developer preview.

| # | Technical Slice | Core Acceptance Criteria | Status |
|---|---|---|---|
| 1 | Same-Thread Live-Stack Yield & Resume | Suspend/resume at mandatory checkpoints preserving native stack & live values; cancel/drop without cross-ABI unwinding | Completed |
| 2 | Managed Execution & Language Core | Precise CFG shadow stack, native stack-limit checks, branches/loops/bounded recursion, dual-platform wakeups | Completed |
| 3 | Multi-Actor & Bounded Mailboxes | `spawn`, one-way casts, async `ask` replies & timeouts, per-sender FIFO, explicit quota backpressure (`resource_exhausted`) | Completed |
| 4 | Rich Values, GC & 3-Level Ledger | `str`/`bytes`/`[int]`/named `struct`, nullable `pid<Actor>`, chunked precise GC, 3-level reservation + `WingsAllocator` & OS footprint ledger | Completed (W^X in-memory object loader; OS process-level memory accounting retained) |
| 5 | Fair Preemption & Network Serving | M:N preemptive scheduler, `send_after` timers, `wings-vm serve` (`stdio`/`--tcp`/`--http`) | Completed |
| 6 | Fault Isolation, Monitors & Supervision | Uncommitted state rollback on fault, `monitor` down notifications, bounded host restart intensity, exit snapshots | Completed |
| 7 | Dual-platform workload and performance gate | Compare with BEAM on the same host on macOS AArch64 and Linux x86-64, with a hard CPU quota on Linux | All four cases passed on [Linux](benchmarks/linux.md). `hot-queue` missed the gate on [shared macOS](benchmarks/macos.md). Bare-metal soaks remain pending. |

Deferred beyond MVP: hot code swapping, transparent hibernation compaction, multi-node distributed clustering, untrusted native plugin sandboxes, and full IDE refactoring suites.

## Key Risks & Mitigations

1. **Cloud jitter and soak coverage**: Shared `macos-15` runners exhibit host scheduling jitter. Short CI samples do not replace [dedicated bare-metal runs](benchmarks/method.md) with a 30s warmup and a 60s sample across 5 alternating pairs.
2. **Dynamic Loader Metadata Outside Global Allocator**: Managed heaps, stack pools, mailboxes, Mach-O/ELF image spans, and global Rust heap allocations/fragmentation (`WingsAllocator`) are tracked explicitly, while OS dynamic-loader (`dyld`/`ld.so`) internal metadata is audited alongside OS process-tree RSS / physical footprint / PSS (`native_memory_ledger`).
3. **Domain Language Adoption Cost**: `wings-lang` does not transparently embed arbitrary Rust crates. We mitigate adoption friction with expressive v2 syntax, zero-compiler-bloat `wings-lsp` tooling, and turnkey `--http` / `--tcp` JSON-RPC serving.

## Other Engineering Milestones

- **M1–M2**: Completed syntax & runtime redesign: multi-file `pub`/`import` modules, top-level `const` / `type` aliases and `fn`/`pub fn`, algebraic `enum`, unified pattern tree (`match`, `if let`, `let ... else`, recursive list/or/guard patterns), `return`/`break`/`continue`, `on down` & `req?` reply context, parameterized `spawn Actor(args...)`, cross-actor generic `[T]` lists, declarative `supervisor` trees, actor-local persistent `map<K, V>`, `bytes` slice/concat, and `int` bitwise ops. Remaining next items: extended 30s/60s bare-metal soak campaigns and deferred language ergonomics (tuples, `protocol`, raw strings).
- **M3**: Million-actor scale. Done: 21-bit actor capability slots (up to `2,097,152` actors per scheduler) with lazily segmented `Slot` / `FastSlot` / `SlotPool` tables (`--actors` exposed in `wings-vm serve`), and `1,000,000` idle actors measured locally; per-actor control blocks slimmed (`FastSlot` packed to 16 B, `SharedMailboxInner` to 304 B, `ActorExecState` owner/`u8`, unpadded process `AccountNode`, heap-free actors skipping `AotHeap`, managed heaps starting at `min(capacity, 2)` slots with incremental `ShadowRoots`/`incoming` charging and idle refund); reclaimable chunked-list MPSC mailboxes with a single recyclable `spare_chunk` and [idle chunk reclamation](internals/mailboxes.md); explicit `ActorSpawnPolicy` (`SchedulerHandle::set_actor_policy`) and bounded child defaults for language `spawn`; `max_timers`/`max_monitors` scheduler configuration; O(1) request shard counts with deadline-indexed expiry and exact early-removal; and gate-free two-step spawn/drop admission. Next: structural slimming of `AotHeap`/`RecordHeap`/`ShadowRoots` toward the `288 B` heap-actor target and a paired `million-idle` BEAM benchmark.
- **M5+**: Independently evaluate idle-boundary static code reload, Linux AArch64 support, and isolated out-of-process extension pools.
