# Wings

**English** | [简体中文](README.zh-CN.md) · [Website & Docs](https://wings-lang.github.io/wings/) · [Releases](docs/contributing/releases.md)

**Wings is a natively compiled programming language for highly concurrent, stateful applications.**

Each actor owns its state and communicates through messages. A chat room, for example, can keep its member list in one actor and handle joins and departures one message at a time.

The `wings` compiler uses LLVM to generate native machine code. Wings Runtime, written in Rust, schedules actors preemptively, collects garbage per actor, enforces resource quotas, and supervises restarts. Deploy a [standalone executable](docs/applications/build.md) with the runtime built in, or load a native module or application bundle with `wings-runtime`.

- **Throughput Goal**: Achieve higher sustained throughput under identical CPU quotas and tail-latency (p99 / p999) constraints.
- **Memory Goal**: Lower total machine memory footprint and raise single-node process density under identical session state, mailbox depth, and active ratios. See [fixed-quota capacity and wakeup latency](docs/benchmarks/memory.md).
- **Primary Platforms**: **macOS AArch64 (Apple Silicon)** and **Linux x86-64**.

> [!IMPORTANT]
> **Early-Stage Notice (`0.0.x`)**: Wings is under rapid early iteration with **no backward-compatibility guarantees**. Language syntax, the managed C ABI, artifact manifests (`manifest.json` / `bundle.json`), CLI flags, and Rust APIs may change with breaking updates—always recompile `.wings` sources after upgrading.

## Current Capabilities

### Language & Frontend

- **Actors & modules**: `actor`, parameterized `spawn`, multiple `state` bindings, declarative `supervisor` (`one_for_one` / `one_for_all` / `rest_for_one`); top-level `const` / `type` / `fn` / `pub fn`, cross-file `pub` / `import`, `as` aliases, and `pub import` re-exports.
- **Scalar types**: `int` (with `& | ^ << >>`), `float`, `bool`, `()`, `str`, `bytes` (`.slice`, `+`), `pid<Actor>`.
- **Composite types**: immutable `struct`, algebraic `enum`, generic immutable `[T]`, persistent `map<K, V>` and canonical opaque `json` documents. Lists and maps can cross actor boundaries unless they contain [actor-local request handles](docs/actors/cancellation.md).
- **Control flow**: `let` / `var`, `if / else`, exhaustive nested `match` (recursive list patterns, or-patterns, guards), `let ... else`, `while` / `for`, `return` / `break` / `continue`.
- **Nullability & errors**: `T?` / `req?`, `== null`, `if let`, `??`, `Result<T, E>`, `Reply<T>`, `ExitReason`, `fail`, `?`.
- **Functions & data**: cross-module generics, field constraints, local closures (including capturing function values) and collection callbacks, packed integers, tuple and record unpacking, byte frame construction and matching, typed JSON fields, raw strings and `?.`, inline reply handlers; see [standard library examples](examples/stdlib.wings) for [text operations](docs/language/types.md) such as `text.trim().len()`.
- **Tooling**: `wings-lsp` provides diagnostics, hover, goto-definition, references, document symbols, rename, completion, formatting, code actions, signature help, inlay hints, and semantic tokens.

### Actor Messaging & Fault Tolerance

- Parameterized `spawn Actor(args...)`.
- One-way messaging with `.tell(...)`.
- Async `.ask(..., timeout: ..., then: cb(ctx...))` with callback context, timeout, and idempotent `req.cancel()`.
- Delayed `send_after(...)`.
- Lifecycle `on down` and `.monitor(...)`.
- Declarative `supervisor` restart trees (`one_for_one` / `one_for_all` / `rest_for_one`).

### Compiler & Runtime

- Precise CFG-based GC root liveness; chunked bitmap non-moving mark-sweep GC with inline single-buffer storage (`BufferStorage::One`).
- O(1) `slot + generation` capability addressing (`Slot <= 24 B`) over lazily segmented process tables and `SlotPool`.
- Request tables growing in 64-slot segments.
- Pooled reusable coroutine stacks and zero-stack direct spawn.
- Chunked lock-free mailboxes with idle chunk reclamation (96 B `SharedMailboxInner`, 64 B `Envelope`).
- Multi-worker preemptive `Scheduler` with zero-allocation intrusive ready lists.
- Three-level `Runtime -> Tenant -> Process` resource admission (64 B `AccountNode`).
- Zero-RMW global Rust allocator and OS process memory accounting (`WingsAllocator` / `native_memory_ledger`).

### Bundling & Network Serving

- Multi-actor bundling via `wings build-app`.
- `wings-runtime serve` over `stdio`, `--tcp` (JSON Lines), and `--http` (JSON-RPC + `GET /healthz`, `/readyz`), with diagnostics (`GET /metrics`, `/faults`, `/info`) isolated on `--admin-http` and read-only triage via `wings-runtime inspect`.
- Event-driven non-blocking `Reactor` with native `kqueue`/`epoll`, slab connection indexing, reply wakeup pipe, and `Condvar` graceful drain.
- Outbound HTTP via the `wings-http` package over asynchronous TCP granted with `--host-io io.tcp` and an explicit `--tcp-allow` policy (see [AI agent sessions](docs/examples/agent.md)).
- Trusted packages can declare [native functions and process ports](docs/applications/hostcall.md) in Wings, running in a child process per actor and alias with explicit `--native` or `--port` grants.

### Source Packages

- Shared [offline package resolution and module scopes](docs/language/modules.md) for the compiler and `wings-lsp`.
- `as` aliases and `pub import` re-exports.
- `wings fetch` pins GitHub source archives by SHA-256; `--vendor` prepares a project for `--frozen` builds.

### Paired BEAM Benchmarks & Known Boundaries

- The manual workflow runs `hot-queue`, `sparse-256` (10,000 actors), `mixed-4k`, and `fairness` on Linux x86-64 under a hard 2-vCPU quota and on macOS Arm64.
- [Benchmark methodology](docs/benchmarks/method.md) explains how to run longer comparisons locally or on shared CI. Dedicated bare-metal sign-off is still pending.
- OS loader metadata outside the Rust allocator is measured at process scope; see [known limits](docs/contributing/limitations.md).

## Quick Start

Prerequisites: Rust `1.100+`, LLVM `23.1` development files, and a C++17 compiler for the emitter shim (`CXX` is respected). `llvm-config` must be on `PATH`, or set `LLVM_SYS_231_PREFIX` to the LLVM installation prefix. macOS can use `brew install llvm`; Linux packages are available from `apt.llvm.org` for LLVM 23. Only the compiler links LLVM. Directory builds emit `program.o` directly; standalone builds also need a host C compiler and linker.

Install the [toolchain](docs/getting-started/install.md) from crates.io. The `wings-compiler` package provides `wings`. Keep it next to the matching `wings-runtime` binary.

```sh
cargo install --locked --version 0.0.6 wings-compiler wings-runtime wings-lsp
wings init demo
wings check demo
echo '{"message":"inc","args":[3]}' | wings run demo
```

Expect `{"reply":3}`. The app and library (`--lib`) templates work offline. See [Create a project](docs/getting-started/project.md) for local dependencies, testing, formatting and the optional HTTP starter from [wings-web](https://github.com/wings-lang/wings-web).

The `0.0.6` template has no tests. For a release example and the matching standalone archive, follow [Installation](docs/getting-started/install.md). In a development checkout, `sh scripts/install_toolchain.sh <new-directory>` installs the tools and archive together. Use that toolchain to create a fresh `demo`, run `wings test demo` and inspect `wings api examples/standard`.

For the examples below, run the commands from the [source tree](docs/getting-started/install.md).

### 1. Static Check & Single-Actor Execution

```sh
# Static syntax, type, and protocol check
cargo run -p wings-compiler -- check examples/counter.wings

# Build a native module for one actor (output directory must not exist)
cargo run -p wings-compiler -- build examples/counter.wings -o target/counter-native

# Execute a JSON Lines message stream (--trusted is for trusted local builds only)
cargo run -p wings-runtime -- run --trusted target/counter-native < examples/counter.messages.jsonl
```

### 2. Multi-Actor Application Bundle & Serving

Use [wings-examples](https://github.com/wings-lang/wings-examples) to try [Wings Rooms](docs/examples/rooms.md) with per-room capacity limits, reconnects, idle cleanup and [HTTP readiness checks](docs/applications/serve.md), or [AI agent sessions](docs/examples/agent.md) with session rotation, snapshot recovery and request deduplication. [Deploy both behind a gateway](docs/applications/gateway.md), look up requests and run concurrent workloads.

```sh
# Compile a multi-actor bundle (includes supervision restart and heartbeat timers)
cargo run -p wings-compiler -- build-app examples/session-service.wings -o target/session-bundle

# Start a multi-worker HTTP server (POST /<handler> and GET /healthz)
cargo run -p wings-runtime -- serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status

# Or start a TCP JSON Lines server
cargo run -p wings-runtime -- serve --trusted target/session-bundle --workers 2 --tcp 127.0.0.1:9000 --rpc boot,dispatch,status
```

HTTP and TCP listeners default to `--max-connections 65536 --idle-timeout-secs 300`. The [connection limit](docs/applications/limits.md) is shared across reactors and separate from the in-flight request table.

`serve` also accepts `--actors <1..=2097152>` (default `256`), `--messages <1..=16384>`, and `--requests <1..=16384>` to size the scheduler actor slot table, the entry actor's message quota (its mailbox bound), and in-flight request table. Multiple `--entry-instances` have independent `state`. By default the network shard selects the entry. Add `--http-partition first-int` to select it by business ID across connections, as in [Rooms](docs/examples/rooms.md).

For Wings applications that own TCP listeners, grant `--host-io io.tcp.listen`. Set `--inbound-max-sockets` separately to bound listeners and accepted connections together (default 1,024). See [network limits](docs/applications/limits.md) and [streaming probes](docs/benchmarks/profiling.md).

Tune [TCP I/O workers](docs/applications/hostcall.md) separately from actor workers. Use [per-target ask windows](docs/actors/ask.md) to limit outstanding work or [batch one-way sends](docs/applications/rust.md) from a Rust host.

### 3. Build a Standalone Executable

Build the compiler and matching runtime archive once from the source tree. Choose a new output filename for each build.

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins --example wings_runtime
target/release/wings build-exe examples/counter.wings -o target/counter
./target/counter --rpc inc,get,add,reset < examples/counter.messages.jsonl
```

Deploy just `target/counter` to a compatible host. It includes the runtime, reads JSON Lines by default and accepts `--tcp` or `--http`. See [standalone builds](docs/applications/build.md) for multi-actor projects and platform requirements.

For short HTTP handlers, try `target/counter --http 127.0.0.1:8080 --http-mode local --rpc inc,get`. Each worker polls its own sockets and runs actors. This mode starts one worker unless you set `--workers`. [Split execution](docs/applications/serve.md) remains the default.

### 4. Development & Verification Commands

```sh
# Inspect checks selected for staged, unstaged, and untracked changes
python3 scripts/verify_incremental.py --plan

# Run selected checks; reuse successful local results when inputs are unchanged
python3 scripts/verify_incremental.py

# Include committed branch changes relative to main
python3 scripts/verify_incremental.py --base main
```

Routine CI uses the same incremental scheduler. Full dual-platform, MSRV, and release verification, including bounded end-to-end native code smoke tests, runs manually through `release.yml` before publishing; paired BEAM benchmarks remain a separate manual workflow. See [Testing and verification](docs/contributing/testing.md) for scope and cache rules.

## Documentation

中文读者请参阅 **[简体中文 README](README.zh-CN.md)** 及 `docs/zh/` 目录下的完整中文文档。

| Topic | Guides |
|---|---|
| Getting started | [What is Wings?](docs/getting-started/introduction.md) · [Installation](docs/getting-started/install.md) · [Your first actor](docs/getting-started/first-actor.md) · [Create a project](docs/getting-started/project.md) · [Start an HTTP service](docs/getting-started/http.md) · [Common errors & quick reference](docs/getting-started/troubleshooting.md) |
| Language basics | [Basic syntax](docs/language/syntax.md) · [Data types](docs/language/types.md) · [Variables and state](docs/language/state.md) · [Functions and recursion](docs/language/functions.md) · [Conditions and loops](docs/language/control-flow.md) · [Pattern matching](docs/language/patterns.md) · [Structs and enums](docs/language/records.md) · [Lists, maps and bytes](docs/language/collections.md) · [Nullable types](docs/language/nullable.md) · [JSON documents](docs/language/json.md) · [Modules and imports](docs/language/modules.md) |
| Actor programming | [Actors and PIDs](docs/actors/pid.md) · [Create an actor](docs/actors/spawn.md) · [Send a message with tell](docs/actors/tell.md) · [Requests and replies with ask](docs/actors/ask.md) · [Timeouts and cancellation](docs/actors/cancellation.md) · [Timers](docs/actors/timers.md) · [Lifecycle and monitor](docs/actors/monitor.md) · [Supervision trees](docs/actors/supervisor.md) · [Errors and effects](docs/actors/errors.md) |
| Applications | [Project structure](docs/applications/structure.md) · [Build and bundle](docs/applications/build.md) · [HTTP and TCP](docs/applications/serve.md) · [Embed in Rust](docs/applications/rust.md) · [Host capabilities](docs/applications/hostcall.md) · [Metrics and diagnostics](docs/applications/observability.md) · [Configuration and limits](docs/applications/limits.md) · [Gateway and workloads](docs/applications/gateway.md) · [Server-side rendering](docs/applications/ssr.md) |
| Examples | [Counter](docs/examples/counter.md) · [Multi-actor session](docs/examples/session-service.md) · [One pending request](docs/examples/session-single-inflight.md) · [Supervision and restart](docs/examples/restart.md) · [Wings Rooms](docs/examples/rooms.md) · [AI agent sessions](docs/examples/agent.md) |
| Runtime internals | [Architecture](docs/internals/architecture.md) · [Native compilation with LLVM](docs/internals/aot.md) · [Actor addressing](docs/internals/addressing.md) · [Scheduling and preemption](docs/internals/scheduler.md) · [Mailboxes and messages](docs/internals/mailboxes.md) · [Garbage collection](docs/internals/gc.md) · [Resource quotas](docs/internals/quotas.md) · [Managed C ABI](docs/internals/abi.md) |
| Benchmarks | [Benchmark methodology](docs/benchmarks/method.md) · [Linux results](docs/benchmarks/linux.md) · [macOS results](docs/benchmarks/macos.md) · [Memory and actor density](docs/benchmarks/memory.md) · [Performance analysis](docs/benchmarks/profiling.md) · [Runtime comparison](docs/benchmarks/comparison.md) |
| Contributing | [Development environment](docs/contributing/setup.md) · [Testing and verification](docs/contributing/testing.md) · [Publishing crates](docs/contributing/publishing.md) · [Release history](docs/contributing/releases.md) · [Known limits](docs/contributing/limitations.md) |

The `0.0.10` [developer preview](docs/roadmap.md) includes two independently runnable applications: [Rooms with HTTP workload comparisons](docs/examples/rooms.md) and [Agent with restart recovery](docs/examples/agent.md). This is a source milestone, not a package release.

The [server-side rendering guide](docs/applications/ssr.md) covers HTML and SSE in `wings-web`, per-tab incremental views in `wings-live`, and the `wings-examples/examples/rooms-ssr` integration.

Before contributing code or documentation, please review [AGENTS.md](AGENTS.md).
