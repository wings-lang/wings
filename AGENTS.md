# Wings Collaboration Guidelines / 协作约定

This document applies to the entire repository. / 本文件适用于整个仓库。

---

## English Guidelines

### Project Identity

- **Wings** is a natively compiled programming language for highly concurrent, stateful applications. Actors own their state and communicate through messages. Use BEAM as a benchmark baseline, not as the product definition.
- **Wings Compiler** (`wings-compiler`) provides the `wings` command. **Wings Runtime** (`wings-runtime`) loads native modules and runs actors. `wings run` and `wings test` use the adjacent runtime binary; `build-exe` embeds the runtime.
- Use “native compilation” and “native module” in user guides. Reserve “ahead-of-time (AOT)” for compiler internals and verification. Keep historical release commands and external tool identifiers accurate.

### Early-Stage Policy (No Backward Compatibility)

- Wings is in its **`0.0.x` early evolution stage with zero backward-compatibility guarantees**.
- Language syntax, keywords, built-in functions, IR instructions, the managed C ABI, artifact manifests (`manifest.json` / `bundle.json`), CLI flags, and public Rust APIs may be directly refactored or replaced whenever a cleaner design emerges.
- **No legacy compatibility baggage**: Remove obsolete syntax forms, enum variants, manifest fields, and transitional shims outright rather than maintaining dual-track compatibility layers.

### Current Capabilities & Remaining Boundaries

- **Implemented & Verified**:
  - Wings frontend and workspace-aware `wings-lsp` (`actor`, declarative `supervisor`, `struct`, `enum`, top-level `const`/`type`/`fn`/`pub fn`, `pub`/`import` cross-file modules, offline `wings.json` package resolution and unsaved overlays in `wings-lsp`, `let`/`var`, multi-`state`, `int`/`float` scalars with bitwise ops on `int`, generic immutable `[T]` including cross-actor lists, `bytes` slice/concat, `str`, canonical opaque `json` documents, persistent `map<K, V>` including cross-actor transfer, non-null `pid<Actor>`, nullable `T?`/`req?` with `== null`/`if let`/`??`, `Reply<T>`/`ExitReason`, `fail`, `return`/`break`/`continue`/`let ... else`, exhaustive nested `match` with recursive list/or/guard patterns, loops, bounded direct/mutual recursion within managed stack frames, local closures, including capturing ones, as `fn(...) -> ...` values, `on down`, reply context, and parameterized `spawn`).
  - LLVM native code backend (precise CFG GC root liveness, superblock/call-site safepoints, single-actor `build`, multi-actor `build-app` bundles, and standalone `build-exe`).
  - Wings Runtime: O(1) `slot + generation` capability addressing, reusable coroutine stack pool, lock-free fast mailboxes, multi-worker preemptive `Scheduler` (per-worker wake bitmasks, sticky affinity, and interleaved direct fast claims), `send_after` timers, `monitor` lifecycle notifications with bounded supervision restarts, three-level resource admission (`Runtime -> Tenant -> Process`), global Rust heap accounting (`WingsAllocator`) + OS footprint ledger (`native_memory_ledger`), asynchronous host capabilities (`hostcall_async`), and `wings-runtime serve` (`stdio` / `--tcp` / `--http` JSON-RPC). The `wings-http` package implements outbound HTTP over asynchronous TCP granted via `--host-io io.tcp`. This grant does not enable listening.
  - Dual-platform paired BEAM benchmark suite (`.github/workflows/benchmark.yml`): `hot-queue`, `sparse-256` (10,000 actors), `mixed-4k`, and `fairness` all passed on [Linux x86-64](docs/benchmarks/linux.md) under a `cgroup v2` hard CPU quota (`20000 / 10000`). On the [shared macOS AArch64 runner](docs/benchmarks/macos.md) (`macos-15`), only `hot-queue` failed the paired gate.
- **Remaining Boundaries** (state honestly in all public docs):
  - **Bounded Micro-Workloads & Dedicated Bare-Metal Soaks**: Linux `cgroup v2` (run `#48770397166`, 5 pairs) `hot-queue` service p99 is `~4.4 µs` vs. BEAM `~9.7 µs` (`sparse-256` 10k actors PSS `~41.1 MiB` vs. `~96.7 MiB` / standalone runtime peak heap `~21.4 MiB`, `mixed-4k` p99 `~6.4 µs` vs. `~10.3 µs` / PSS `~24.5 MiB` vs. `~66.5 MiB`, `fairness` CPU throughput `~2,206.6/s` vs. `~61.2/s`, heartbeat p99 `~250 µs` vs. `~640 µs`), and local Apple Silicon `hot-queue` service p99 is `~5.4 µs` vs. BEAM `~14.5 µs` (`fairness` heartbeat p99 `~218 µs` vs. `~445 µs`, `sparse-256` standalone runtime peak heap `~20.1 MB` / OS footprint `~6.0 MB`); CI runs bounded 3–5s windows on shared cloud VMs (where virtualized 3-vCPU `macos-15` runners can exhibit hypervisor tail jitter), while 30s/60s 5-pair scripts remain for dedicated bare-metal runs.
  - **Dynamic Loader Metadata**: Rust global heap allocations/fragmentation (`WingsAllocator`) and Mach-O/ELF image spans are tracked explicitly, while internal OS dynamic loader (`dyld` / `ld.so`) structures outside the Rust allocator are observed at the whole-process RSS/PSS/footprint level rather than per-tenant sub-accounts.
  - **Actor Count Limits**: One scheduler accepts up to `2,097,152` actor slots (segmented, allocated on first use) and a `16,384`-entry request table; timers and monitors default to `1,024` each per scheduler (`SchedulerConfig::max_timers` / `max_monitors` are configurable), and each worker holds at most `16,384` suspended tasks. `1,000,000` idle scalar actors have been measured locally (`scheduler_sparse`, cold creation about `228 B/actor` heap and `249 B/actor` RSS on Apple M3 Pro; see [memory.md](docs/benchmarks/memory.md)), with no paired BEAM run at that scale yet.
  - **Post-MVP Language Features**: `wings-lsp` uses full-document text sync (`change: 1`) without ranged incremental edits; maps are not comparable with `==`/`!=`; `protocol` currently checks structural fields only and does not support full method constraints or trait dispatch.

### Core Architecture & Implementation Rules

- **Runtime scope**: Wings Runtime supports application servers. It handles scheduling, isolation, resource accounting and bounded host I/O. Implement business protocols, routing, authentication policies and subscription logic in independent Wings packages or applications.
- **Before extending the runtime**: First try to implement the feature in Wings using existing capabilities. If that is insufficient, identify the missing primitive and expose the smallest reusable capability with explicit grants and resource limits. For example, `wings-http` implements outbound HTTP over `io.tcp`. Follow the same split for streaming: the runtime manages connection lifetimes and backpressure; packages handle SSE events and WebSocket frames.
- **Workspace Dependency Isolation**: Strictly preserve the acyclic crate graph (`docs/internals/architecture.md`). `wings-lsp` must never depend on IR, LLVM, or the runtime; `wings-runtime` (including dev-dependencies) must never depend on frontend, sema, IR, LLVM, or `wings-compiler`.
- **Execution & State Isolation**: All business values are immutable and actors share no mutable business memory. `send` / `ask` / `spawn` / `send_after` / `monitor` side effects take effect at the call site and are not rolled back on handler failure; state updates and auto-replies commit only upon normal return.
- **Preemption & Safety Boundary**: Preemption relies on compiler-inserted safepoints and atomic flag polling; long runtime operations (GC, large `bytes`/`str` operations) must check budget and cancellation in bounded chunks. Rust panics/unwinds must never cross the managed C ABI (`corosensei` disables `unwind`).
- **Precise GC & Three-Level Admission**: Per-process precise non-moving mark-sweep GC tracks live roots via an explicit shadow stack. Growable allocations reserve `Process -> Tenant -> Runtime` quotas upfront, roll back atomically on failure, and refund completely upon termination.

### Documentation & Verification Workflow

- **Bilingual Sync**: Keep `README.md`, `README.zh-CN.md`, and the parallel English (`docs/`) and Simplified Chinese (`docs/zh/`) trees synchronized. The site builds directly from Markdown. Match page paths, order, and TODO status across languages. Keep prose concrete and restrained.
- **Documentation scope**: Organize pages by topic and reader task. Keep each page focused, link related pages, and explicitly mark planned content as TODO. Do not add ad-hoc verification logs, one-off proposals, duplicate instructions, or fragmented ADR files.
- **Daily Checks**: Run `python3 scripts/verify_incremental.py` for working-tree changes, adding `--base main` for committed branch changes. Inspect with `--plan`; `--all` expands incremental scope only. Daily PR/`main` CI uses `incremental`; do not run full release CI or paired benchmarks for every edit/commit. Failed/interrupted checks must never become cached success.
- **Pre-Release Checks** (manual `.github/workflows/release.yml`: dual native, MSRV `1.100.1`, and site jobs; branch protection must separately require `incremental`):
  - `cargo fmt --all -- --check`
  - `cargo clippy --workspace --all-targets --locked -- -D warnings`
  - `cargo +1.100.1 check --workspace --all-targets --locked`
  - `cargo test --workspace --tests --locked && cargo test --workspace --doc --locked`
  - Run the full scalar suite and bounded smoke after building the CLI, runtime and examples. Daily incremental checks include `verify_scalar_aot.py --check-regressions` for allocation failures, record pressure and list message roots. Investigate the default-branch nightly issue until both platforms pass. Build `site/` for documentation/website changes through the incremental scheduler.

---

## 中文约定

### 项目定位与命名

- **Wings** 是一门面向高并发有状态应用的原生编译型编程语言。每个 Actor 独立管理状态，通过消息协作。BEAM 用于性能对照，不作为产品定位。
- **Wings Compiler**（`wings-compiler`）提供 `wings` 命令。**Wings Runtime**（`wings-runtime`）加载原生模块并运行 Actor。`wings run` 和 `wings test` 调用同目录的运行时，`build-exe` 将运行时打包进可执行文件。
- 使用指南采用“原生编译”“原生模块”等表述。讨论编译原理和验证时可用“提前编译（AOT）”。保留历史版本的真实安装命令和外部工具的接口名。

### 早期阶段原则（无需向后兼容）

- 项目当前处于 **`0.0.x` 早期演进阶段，不承诺任何向后兼容**。
- 语言语法、关键字、内置函数、IR 指令、受管 C ABI、产物清单（`manifest.json` / `bundle.json`）、CLI 参数与 Rust 库公开接口均可直接按更优方案重构或替换。
- **禁止保留历史兼容包袱**：演进设计时直接删除旧写法、旧枚举变体、旧字段或过渡适配层，不维护双轨兼容路径，优先保证代码精简、边界清晰与实现健壮。

### 当前进度与保留边界

- **已跑通并纳入自动化门禁**：
  - Wings 前端与支持多文件工作区和离线 `wings.json` 包解析及未保存缓冲区的 `wings-lsp`（`actor`、声明式 `supervisor`、`struct`、`enum`、顶层 `const`/`type`/`fn`/`pub fn`、`pub`/`import` 跨文件模块、`let`/`var`、多 `state`、`int`/`float` 标量（`int` 含位运算）、含跨 Actor 传递的泛型不可变列表 `[T]`、含切片/拼接的 `bytes`、`str`、规范化不透明 `json` 文档、支持跨 Actor 传输的持久化 `map<K, V>`、非空 `pid<Actor>`、可空 `T?`/`req?` 及 `== null`/`if let`/`??`、`Reply<T>`/`ExitReason`、`fail`、`return`/`break`/`continue`/`let ... else`、支持递归列表/或模式/守卫的穷尽嵌套 `match`、循环、受管栈帧内的有界直接/互递归、`fn(...) -> ...` 类型的局部闭包函数值（含捕获型）、`on down`、回调上下文与参数化 `spawn`）。
  - LLVM 原生编译后端（精确 CFG GC 根、超块与调用点检查、单 Actor 模块 `build`、多 Actor 应用包 `build-app` 和单文件程序 `build-exe`）。
  - Wings Runtime：O(1) `slot + generation` 能力寻址、可复用协程栈池、无锁快速邮箱、多 worker 抢占式 `Scheduler`（按 worker 定向唤醒位图、亲和窃取路由、短消息快路径与挂起任务 1:1 切片交错）、`send_after` 定时器、`monitor` 生命周期通知与有界监督重启、三级资源账户（`Runtime -> Tenant -> Process`）、全局 Rust 堆分配与碎片统计（`WingsAllocator`）及 OS 物理内存对账（`native_memory_ledger`），异步宿主能力（`hostcall_async`），以及 `wings-runtime serve`（`stdio` / `--tcp` / `--http` JSON-RPC）。出站 HTTP 由 `wings-http` 包基于异步 TCP 实现，`--host-io io.tcp` 只授予出站连接能力，不开启监听。
  - 双平台 BEAM 配对基准（`.github/workflows/benchmark.yml`）：[Linux x86-64](docs/zh/benchmarks/linux.md) 在 `cgroup v2` 硬 2-vCPU 配额（`20000 / 10000`）下通过 `hot-queue`、`sparse-256`（10,000 Actor）、`mixed-4k` 与 `fairness` 四组门禁；[共享 macOS AArch64 runner](docs/zh/benchmarks/macos.md)（`macos-15`）仅 `hot-queue` 未通过配对门禁。
- **保留边界说明**（对外说明时须如实保留边界）：
  - **有界微基准与裸金属长稳边界**：Linux `cgroup v2` 下（run `#48770397166`，5 对）`hot-queue` 服务 p99 约 `4.4 µs`（BEAM 约 `9.7 µs`，`sparse-256` 万级 Actor PSS 约 `41.1 MiB` vs `96.7 MiB` / 单个运行时进程的峰值堆约 `21.4 MiB`，`mixed-4k` p99 约 `6.4 µs` vs `10.3 µs` / PSS 约 `24.5 MiB` vs `66.5 MiB`，`fairness` 计算完成率约 `2,206.6/s` vs `61.2/s`、心跳 p99 约 `250 µs` vs `640 µs`），本机 Apple Silicon 上 `hot-queue` 服务 p99 约 `5.4 µs`（BEAM 约 `14.5 µs`，`fairness` 心跳 p99 约 `218 µs` vs `445 µs`，`sparse-256` 单个运行时进程的峰值堆约 `20.1 MB` / OS 占用约 `6.0 MB`）；CI 采用有界 3–5s 窗口（共享虚拟化 3-vCPU `macos-15` runner 存在宿主机调度抖动），独占物理机长稳验收仍使用默认 30s/60s 五对脚本。
  - **系统动态装载器元数据**：Rust 全局堆分配/碎片（`WingsAllocator`）与模块映像跨度已显式追踪，Rust 分配器之外的系统动态装载器（`dyld`/`ld.so`）内部元数据按整进程 RSS/PSS/footprint 口径对账，未做租户级拆分。
  - **Actor 数量上限**：单个调度器最多 `2,097,152` 个 Actor 槽位（分段、首次使用时分配）与 `16,384` 项请求表；每个调度器的定时器与 monitor 默认各 `1,024` 个（`SchedulerConfig::max_timers` / `max_monitors` 可调），每个 worker 最多同时持有 `16,384` 个挂起任务。本机已实测 `1,000,000` 个空闲标量 Actor（`scheduler_sparse`，Apple M3 Pro 冷创建约 `228 B/actor` 堆、RSS 约 `249 B/actor`，见 [memory.md](docs/zh/benchmarks/memory.md)），该规模尚无 BEAM 配对数据。
  - **后续语言特性**：`wings-lsp` 当前采用整文档同步（`change: 1`），暂不支持增量范围编辑；Map 不支持 `==`/`!=`；`protocol` 目前仅检查结构字段，不支持完整方法约束或 trait 分派。

### 核心架构与实现约束

- **运行时定位**：Wings Runtime 为应用服务器提供调度、隔离、资源记账和有界宿主 I/O。业务协议编解码、路由、鉴权策略和订阅逻辑放在独立 Wings 包或应用中。
- **扩展运行时前的判断标准**：先尝试用现有能力在 Wings 中实现。确有缺口时，说明缺少哪项基础能力，只向运行时增加可复用、显式授权且有资源上限的最小接口。例如，`wings-http` 基于 `io.tcp` 实现出站 HTTP。流式通信也应按此分工：运行时管理连接生命周期和背压，Wings 包处理 SSE 事件与 WebSocket 帧。
- **Workspace 依赖隔离**：严格维持无环依赖（见 `docs/zh/internals/architecture.md`）。`wings-lsp` 不得依赖 IR、LLVM 或运行时；`wings-runtime`（含测试依赖）不得依赖前端、语义分析、IR、LLVM 或 `wings-compiler`。
- **执行与状态隔离**：业务值不可变，Actor 之间不共享可变业务数据。`send` / `ask` / `spawn` / `send_after` / `monitor` 副作用在调用点生效，handler 失败不回滚已发出副作用；状态更新与自动回复仅在正常返回后提交。
- **抢占与安全边界**：抢占依赖编译器强制 safepoint 与原子标志轮询，runtime 长操作（如 GC、大字节/字符串处理）必须分块检查预算与取消。严禁 Rust panic/unwind 跨越受管 C ABI（`corosensei` 禁用 unwind 特性）。
- **精确 GC 与三级准入**：进程内精确、非移动 mark-sweep GC，活跃引用通过显式 shadow stack 维护。可增长资源在分配前经过 `Process -> Tenant -> Runtime` 三级准入，失败原子回滚，退出完整退账。
- **代码组织**：保持单文件职责聚焦，避免巨型源文件堆积；跨模块共享校验与错误类型（如 `RuntimeError`），减少字符串拼接与重复样板代码。

### 写作、验证与发布流程

- 日常仅运行 `python3 scripts/verify_incremental.py`，包含分支已提交改动时加 `--base main`，`--plan` 查看计划；`--all` 也只是全部增量检查。PR/`main` CI 使用 `incremental`；完整双平台、MSRV、AOT 检查仅发布前手动触发 `release.yml`，BEAM 基准另行手动运行。分支保护需单独改为要求 `incremental`；失败或中断不得缓存为成功。
- 同步维护根目录 `README.md`、`README.zh-CN.md` 和 `docs/`（英文）、`docs/zh/`（简体中文）。官网直接从 Markdown 构建；中英文页面路径、顺序和 TODO 状态保持一致。表达具体、克制。
- 文档按主题和读者任务组织，每篇只讲一个主题，相关内容相互链接，尚未实现的内容明确标注 TODO。不新增临时验证日志、一次性提案、重复说明或碎片化 ADR 文件。
- 崩溃、非法访存与分配失败注入只能在带 CPU/墙钟/core 限制的隔离测试子进程内执行，不在宿主机直接制造无界资源耗尽。
- 日常增量检查通过 `verify_scalar_aot.py --check-regressions` 验证分配失败、记录堆容量边界和列表消息根。默认分支的 nightly 告警由 GitHub Issue 跟踪，直至双平台通过。
- 包发布遵循 `Apache-2.0` 许可证与 `docs/zh/contributing/publishing.md` 依赖顺序，仅在维护者明确要求时手动执行。
