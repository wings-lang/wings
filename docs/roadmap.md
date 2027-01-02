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

Completed verification tooling and regressions in this repository:
- **Shrunk counterexample replay**: `examples/standard/pbt.wings`, `examples/test-pbt-request-group.wings`, `wings-compiler` (`test_replay.rs`, `test_runner.rs`), and `wings-sema` (`testsuite.rs`) persist shrunk event sequences and failing invariant IDs; `wings test --replay` replays saved events without real networking or sleep and reports invariant divergence (`crates/wings-compiler/tests/pbt_replay.rs`).
- **Actor-driven request coordination**: `examples/test-coordination.wings` drives `race`, `any`, and `all_settled` with real actors across pre-admission rejection, simultaneous completion, timeout, cancellation, and stale cross-generation replies.
- **Live contract & affected-test regressions**: `crates/wings-compiler/tests/api_contract_live.rs` checks `wings api --format json` against live HTTP calls and signature drift; `crates/wings-compiler/tests/test_affected_e2e.rs` checks `wings test --affected` against cold full runs; `scripts/measure_test_startup.py` separates build vs per-case startup at 100 and 1,000 cases.
- **Runtime, overload, conformance & toolchain harnesses**: `scripts/measure_app_soak.py` reads `allocator_requested_bytes`, `requests_active`, `requests_ready`, `host_io_inflight`, and verifies actual draining via `DrainReport`; `scripts/measure_overload.py` runs live HTTP comparisons between fixed windows and `AskWindow`; `scripts/verify_conformance.py` drives compiled SUTs with bounded BFS and divergence replay; `scripts/verify_external_packages.py` enforces pinned commit/archive verification without silent local fallback; `scripts/measure_toolchain_p1_9.py` measures 10/100/500-module compilation/LSP latency, mixed-load p99, actor exit cleanup, and `io.store` writes; `scripts/measure_p2_kernel.py` profiles `io.store` (64 key-lock shards), HTTP pending-reply scans (`cli/serve/reactor/pending.rs`), and actor-exit request retirement.

Remaining open verification items:

1. **TODO: Remote publication of synced external packages.** Local branches/repos for `wings-http` (streaming/SSE), `wings-web`, `wings-live`, `wings-sqlite`, `wings-journal`, `wings-json`, `wings-log`, `wings-metrics`, `wings-time`, `wings-url`, `wings-examples`, `wings-redis`, `wings-pg`, and `wings-vscode` are aligned with Wings `0.0.7` and verified via `scripts/verify_external_packages.py --mode pinned`. Publishing/tagging those commits to remote GitHub repositories remains pending maintainer release.
2. **TODO: Independent onboarding.** Ask a developer unfamiliar with the compiler to add and test a Rooms capacity limit on a clean machine, deploy it, then trace a slow request. Record steps that require maintainer help. Automated regressions cannot substitute for a real human developer exercise.
3. **TODO: Production soak runs (2h / 8h, P2.1).** Run `scripts/measure_app_soak.py` against [Rooms](examples/rooms.md) (with periodic entry restarts), [Agent](examples/agent.md) (`io.tcp` + `io.store` rotation), and a mixed streaming/security/storage workload (`io.tcp.listen` + `rand.bytes` + `config.get` + `sha256`/`hmac_sha256` + `wings-redis`) for 30 minutes, 2 hours, and 8 hours in a single process to verify zero FD/slot/heap/RSS drift across drains.
4. **TODO: Linux AArch64 live runner & CI execution (P2.2).** `aarch64-unknown-linux-gnu` target gating and the `ubuntu-24.04-arm` matrix entry in `.github/workflows/release.yml` are in place; run full native build, test, and AOT verification on a real Linux ARM64 host or GitHub Actions `ubuntu-24.04-arm` runner.
5. **TODO: Bottleneck-gated runtime refactors.** `io.store` now shards locks across 64 key buckets (`host/store.rs`). Use the P1.2/P1.3/P1.9 and `scripts/measure_p2_kernel.py` measurements on target hardware before further changing HTTP pending-poll structures (`cli/serve/reactor/pending.rs`) or actor-exit request cleanup (`scheduler/requests.rs`).
6. **TODO: Long-window comparisons & dedicated hardware.** Run the [paired suite](benchmarks/method.md) locally and on quota-limited Linux CI. When isolated cores are available, repeat the [worker scaling experiment](benchmarks/profiling.md) (1–16 workers, 30s warmup / 60s sample / 5 pairs) separately from shared-runner results.
7. **TODO: Flagship application dogfooding (P2.4).** Build and self-host 1–2 realistic multi-module Wings services (for example, a multi-tenant AI Agent / Webhook orchestration gateway combining `wings-web`, `wings-live`, `wings-http` SSE, `hmac_sha256` + `ct_eq` signature verification, `config.get`, `rand.bytes`, `wings-pg` / `wings-redis`, and `--drain-timeout-secs` rolling restarts) to exercise concurrency, frequent GC, and recovery end to end.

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
- **M3**: Million-actor scale. Done: 21-bit actor capability slots (up to `2,097,152` actors per scheduler) with lazily segmented `Slot` / `FastSlot` / `SlotPool` tables (`--actors` exposed in `wings-runtime serve`), and `1,000,000` idle actors measured locally; per-actor control blocks slimmed (`FastSlot` packed to 16 B, `SharedMailboxInner` to 96 B with on-demand `AtomicPtr` queue controls, `ActorExecState` to 24 B with tagged heap/dormant pointer and `u8` owner, 64 B `AccountNode`, heap-free actors skipping `AotHeap`, managed heaps starting at `min(capacity, 2)` slots with incremental `ShadowRoots`/`incoming` charging and idle refund); reclaimable chunked-list MPSC mailboxes with a single recyclable `spare_chunk` and [idle chunk reclamation](internals/mailboxes.md) backed by a 1,024-entry per-worker warm table; bounded [envelope payload recycling](internals/mailboxes.md) through per-thread caches and capped global pools; explicit `ActorSpawnPolicy` (`SchedulerHandle::set_actor_policy`) and bounded child defaults for language `spawn`; `max_timers`/`max_monitors` scheduler configuration; O(1) request shard counts with deadline-indexed expiry and exact early-removal; gate-free two-step spawn/drop admission; module-level initial heap templates with hibernation parking (`235 B` per created heap-bearing actor and `532 B` after clear and drain); and a paired `million-idle` BEAM benchmark.
- **M5+**: Independently evaluate idle-boundary static code reload and isolated out-of-process extension pools (Linux AArch64 target support is wired in source and pending live `ubuntu-24.04-arm` CI sign-off).

## Deferred Tooling and Application Options (P2 — Start Only When Trigger Conditions Are Met)

- **TODO: Text and encoding.** Unpadded Base64URL (`to_base64url` / `from_base64url`) and SHA-256 / HMAC-SHA-256 / `ct_eq` are now implemented. When independent parsers repeat the same work, specify the return type and missing delimiter behavior for `split_once`, and CRLF and trailing newline handling for `lines`.
- **TODO: Numbers and reusable packages.** `float.floor`, `ceil`, `round`, and `sqrt -> float?` are now implemented. Prototype unit conversions, `Result` helpers, `Set`, `Queue`, dates and retries in Wings packages when applications share the same requirements. Keep protocol-specific rules in packages.
- **TODO: Typed client generation & loopback contract checks (P2, deferred).** `wings api --format json` exports application contracts and is verified against live HTTP calls (`api_contract_live.rs`). Generating TypeScript declarations, typed clients, and OpenAPI specs in a separate package is deferred until a real client consumes the exported contract. Existing `kind: lib` packages and `wings init --lib` already cover source libraries, so no native `--library` ABI is needed.
- **TODO: Incremental `check` semantic cache (P2, deferred).** `scripts/measure_toolchain_p1_9.py` now measures cold start, leaf edits, and public-signature edits across 10, 100, and 500 modules. Dependency-invalidated semantic caching (separate from the native build cache) is deferred until multi-package measurements confirm semantic analysis is the primary bottleneck.
- **TODO: Shared protocol/storage helpers (deferred).** `examples/standard/coordination.wings` and `examples/test-coordination.wings` already cover `race`, `any`, and `all_settled` with real actors without adding a runtime Promise model. Extracting shared storage, async-test, SSE, and WebSocket helpers from Agent and streaming examples is deferred until a second caller exists.
- **TODO: Bounded liveness checking (P2, deferred).** Start only after P1.4 conformance runs stably replay and a real wait or starvation issue appears; report wait cycles or search-bound exhaustion with explicit fairness and resource assumptions against TLA+ models.
- **TODO: Composed service doubles (P2, deferred).** Start when multiple applications repeat the same clock, in-memory store, and simulated network assembly via service PIDs.
- **TODO: Source query tooling (P2, deferred).** Start when handler summaries stabilize and cross-entry CLI/editor queries for public symbols, signatures, effects, and capabilities are needed.
- **TODO: Multi-core scaling & active workload memory baselines (P2, deferred).** Multi-worker scaling (1–16 workers) requires dedicated isolated cores; active workload memory profiling (scalar, map/timer, burst-then-idle actors, TLS connections) waits on comparable P1.2 soak baselines.
- **TODO: Language extensions, shared multi-app scheduler, and separate `wings lint` (P2, deferred).** Evaluate `protocol` method constraints, error conversions, cross-module generic inference, or collection helpers only when real applications hit reproducible expressiveness limits (prefer library solutions). Keep multi-app shared scheduling and an independent `wings lint` command deferred until separate runtimes or `wings check --deny-warnings` prove insufficient.
- **TODO: Tenant-scoped read-only snapshots (`persistent_term`-like capability, P2, deferred).** Shared-value lifetime and accounting are verified; start only when real applications hold read-heavy configuration, routing tables, or dictionaries with rare updates and measurements show existing `SharedBytes` / `SharedScalarMap` fanout or per-actor retention hurts application targets. Isolate per tenant with separate read and publish grants, construct and admit new versions before atomic replacement, bound coexisting old/new memory, and reclaim old versions only after slow readers release them.
- **TODO: Sharded KV as a Wings package (P2, deferred).** Start only when real multi-actor applications read and write the same key set heavily enough that a single stateful actor's mailbox backlog or request p99 becomes a bottleneck and operations can be partitioned independently by key. Route keys to a fixed set of shard actors owning private maps, define per-key ordering, shard capacity, full-queue responses, and restart semantics, and compare single-actor vs. sharded throughput, p99, and memory under the same resource budget.
