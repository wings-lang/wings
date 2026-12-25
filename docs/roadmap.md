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
| 5 | Fair Preemption & Network Serving | M:N preemptive scheduler, `send_after` timers, `wings-runtime serve` (`stdio`/`--tcp`/`--http`) | Completed |
| 6 | Fault Isolation, Monitors & Supervision | Uncommitted state rollback on fault, `monitor` down notifications, bounded host restart intensity, exit snapshots | Completed |
| 7 | Dual-platform workload and performance gate | Compare with BEAM on the same host on macOS AArch64 and Linux x86-64, with a hard CPU quota on Linux | All four cases passed on [Linux](benchmarks/linux.md). `hot-queue` missed the gate on [shared macOS](benchmarks/macos.md). Bare-metal soaks remain pending. |

Deferred beyond MVP: hot code swapping, transparent hibernation compaction, multi-node distributed clustering, untrusted native plugin sandboxes, and full IDE refactoring suites.

## Verification priorities

**TODO: Independent onboarding.** Ask a developer unfamiliar with the compiler to add and test a Rooms capacity limit on a clean machine, deploy it, then trace a slow request. Record steps that require maintainer help. The example regressions do not substitute for this exercise.

1. **TODO: Sustained application workloads.** Use the bounded [Rooms](examples/rooms.md) driver and [Agent](examples/agent.md) session rotation to compare [memory after repeated drains](benchmarks/memory.md) at the same live workload without restarting the process.
2. **TODO: Long-window comparisons.** Run the [paired suite](benchmarks/method.md) locally and on quota-limited Linux CI. Report correctness and performance separately. These checks do not require a dedicated host.
3. **TODO: Dedicated hardware.** When isolated cores are available, repeat the [worker scaling experiment](benchmarks/profiling.md) before tuning the scheduler. Record the 30s/60s, five-pair bare-metal results separately from shared-runner results.

## Key Risks & Mitigations

1. **Cloud jitter and soak coverage**: Shared `macos-15` runners exhibit host scheduling jitter. Short CI samples do not replace [dedicated bare-metal runs](benchmarks/method.md) with a 30s warmup and a 60s sample across 5 alternating pairs.
2. **Dynamic Loader Metadata Outside Global Allocator**: Managed heaps, stack pools, mailboxes, Mach-O/ELF image spans, and global Rust heap allocations/fragmentation (`WingsAllocator`) are tracked explicitly, while OS dynamic-loader (`dyld`/`ld.so`) internal metadata is audited alongside OS process-tree RSS / physical footprint / PSS (`native_memory_ledger`).
3. **Domain Language Adoption Cost**: Wings does not transparently embed arbitrary Rust crates. We mitigate adoption friction with expressive v2 syntax, zero-compiler-bloat `wings-lsp` tooling, and turnkey `--http` / `--tcp` JSON-RPC serving.

## Reliability and Language Contracts

Rust tests cover GC roots before and after optimization, three-level quota accounting, and cleanup on cancellation or actor exit. Differential quota tests shrink failing generated sequences to a minimal reproducing subsequence, and concurrent tests record thread ID, shard ID, phase, and event order through contention, hold, and cross-thread release; a seed reproduces inputs, not thread scheduling. The TLA+ models in `specs/tla/` cover sharded quotas, scheduler wakeups, the `monitor` and `ask` lifecycles, and single-account quota liveness: a waiting request owner retries while every request fits individually, holders release fairly, and each thread's action group is weakly fair, so waiting requests eventually acquire. The liveness model does not bound wait time under continuous contention. Manual TLC checks apply only to the modeled steps, parameters, and fairness assumptions, not to the Rust implementation itself.
- **TODO: Language contracts (P3, deferred, no target release).** Start with actor state invariants, then consider function preconditions, postconditions, and purity. Decide which checks require static proofs and how runtime checks would consume budget and interact with [state commits and side effects](actors/errors.md). An optional offline AnTT experiment would cover only whether a rejected reservation restores all three account balances in a sequential model.

## Other Engineering Milestones

- **M1–M2**: Modules, functions, enums, patterns, loops, supervision and persistent collections are available. The language also supports [tuples and record destructuring](language/records.md), [byte frames](language/collections.md), raw strings, JSON literals and optional access.
- [Known limits](contributing/limitations.md) lists current language boundaries. The [functions](language/functions.md) and [collections](language/collections.md) guides distinguish supported behavior from unscheduled design questions.
- **M3**: Million-actor scale. Done: 21-bit actor capability slots (up to `2,097,152` actors per scheduler) with lazily segmented `Slot` / `FastSlot` / `SlotPool` tables (`--actors` exposed in `wings-runtime serve`), and `1,000,000` idle actors measured locally; per-actor control blocks slimmed (`FastSlot` packed to 16 B, `SharedMailboxInner` to 112 B with on-demand queue controls, `ActorExecState` owner/`u8`, 64 B `AccountNode`, heap-free actors skipping `AotHeap`, managed heaps starting at `min(capacity, 2)` slots with incremental `ShadowRoots`/`incoming` charging and idle refund); reclaimable chunked-list MPSC mailboxes with a single recyclable `spare_chunk` and [idle chunk reclamation](internals/mailboxes.md) backed by a 1,024-entry per-worker warm table; bounded [envelope payload recycling](internals/mailboxes.md) through per-thread caches and capped global pools; explicit `ActorSpawnPolicy` (`SchedulerHandle::set_actor_policy`) and bounded child defaults for language `spawn`; `max_timers`/`max_monitors` scheduler configuration; O(1) request shard counts with deadline-indexed expiry and exact early-removal; gate-free two-step spawn/drop admission; module-level initial heap templates with hibernation parking (`263 B` per created heap-bearing actor and `552 B` after clear and drain); and a paired `million-idle` BEAM benchmark.
- **M5+**: Independently evaluate idle-boundary static code reload, Linux AArch64 support, and isolated out-of-process extension pools.

## Deferred Tooling and Application Options

- **TODO: Application contract export (P2, deferred).** `wings api` currently describes built-ins only. First export language-neutral parameter and reply types from an application's public RPC and HTTP entries, then generate TypeScript declarations on demand. Existing `kind: lib` packages and `wings init --lib` already cover source libraries, so no native `--library` ABI is needed. Revisit when a real typed client consumes an application.
- **TODO: Incremental `check` analysis (deferred).** Small example checks currently take close to process startup time, so caching a full `Analysis` by single-file digest risks missing dependency interface changes. Measure cold start, leaf edits, public-interface edits and post-save diagnostics in a large multi-package project first; if semantic analysis dominates, design dependency-based invalidation and compare incremental with full diagnostics. The native build cache runs after semantic analysis and cannot accelerate `check`; `wings-lsp` already keeps the dependency graph for single-file edits.
- **TODO: Shared scheduler for multiple applications (deferred).** The scheduler module registry replaces a table of at most 32 modules. Confirm that separate runtimes are too expensive before designing cross-application symbol isolation, entry routing, resource accounting and fault isolation.
- **TODO: Additional request coordination patterns (deferred).** [`all_keyed`](actors/cancellation.md) is available in `examples/standard/keyed_group.wings`. Consider `race`, `any` and `all_settled` only when applications need them, without adding a runtime Promise model.
- **TODO: Separate `wings lint` command (deferred).** `wings check --deny-warnings` and `wings explain` cover the current warnings. Revisit an independent lint command only if more rules need separate configuration.
