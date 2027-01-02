---
order: 6
---

# 风险与里程碑

## 演进原则

项目处于 `0.0.x` 早期阶段，**不保留任何历史兼容包袱**：语言语法、内置 API、IR、受管 C ABI、产物清单与宿主 Rust 接口均可直接做破坏性调整，以最快速度收敛架构与性能目标。在 `0.0.x` 期间，`SCALAR_ABI_VERSION` 仅作为编译产物与运行时之间的二进制布局校验号递增以防止误加载；受管 C ABI 的正式定版与版本号重置为 `v1` 将统一留到 `0.1.0` 阶段处理。

## 开发者预览计划（M4）

[Wings Rooms 实时房间服务](examples/rooms.md)在 `0.0.5` 验证了状态隔离和路由，在 `0.0.6` 验证了会话生命周期和入口重启。[AI Agent 会话编排](examples/agent.md)在 `0.0.7` 验证了异步 I/O，在 `0.0.8` 验证了状态恢复。完成源码里程碑不代表已向 crates.io 发布。

| 目标版本 | 工作重点 | 验收标准 |
|---|---|---|
| `0.0.5` | 真实业务工程（已实现） | HTTP 冒烟测试覆盖创建房间、加入、退出、查询成员和不同房间的状态隔离。 |
| `0.0.6` | 业务可靠性（已实现） | 重连后按 ID 路由到仍存活的原房间，空闲房间释放 Actor 槽位；邮箱满时返回 HTTP 503，`/readyz` 反映入口 Actor 有界重启后的就绪状态。 |
| `0.0.7` | 外部异步 I/O（已实现） | AI Agent 通过异步宿主调用访问真实 HTTP 服务，能编解码 JSON、关联请求与回复，并处理超时和取消。 |
| `0.0.8` | 状态恢复（已实现） | 进程重启后重新打开 Agent 会话，从快照和后续事件恢复业务状态。重复提交已完成的请求 ID 不会再次执行操作。 |
| `0.0.9` | 应用测试与部署（已实现） | 两个项目均可通过[回环网关](applications/gateway.md)部署，能按请求 ID 查询日志，并可重复运行端到端测试和并发业务负载测试。 |
| `0.0.10` | 开发者预览（源码已实现） | [Rooms](examples/rooms.md) 和 [Agent](examples/agent.md) 均可作为独立可执行文件运行。Rooms 提供可重复的入口直调、按 ID 路由、网关和 Node 对照测试。 |

每个项目都应能按说明独立构建、启动，并通过端到端测试验证主要业务流程和至少一种故障恢复路径。

## MVP 七项技术切片进度

第 1–6 项验证编译和运行时功能，第 7 项验证双平台性能与内存。通过这些技术门禁不代表已满足开发者预览的业务验收标准。

| 序号 | 技术切片 | 核心验收要求 | 当前状态 |
|---|---|---|---|
| 1 | 同线程活栈让出与恢复 | 强制检查点挂起恢复、保留原生栈与活跃值、取消/丢弃不跨 ABI unwind | 已完成 |
| 2 | 受管执行与语言基础 | 精确 CFG shadow stack、原生栈界检查、分支/循环/有界递归、双平台唤醒 | 已完成 |
| 3 | 多进程与有界邮箱 | `spawn`、单向发送、异步 `ask` 回复与超时、单发送者 FIFO、配额显式背压（`resource_exhausted`） | 已完成 |
| 4 | 业务值、GC 与三级账本 | `str`/`bytes`/`[int]`/具名 `struct`、可空 `pid<Actor>`、分块精确 GC、三级预留 + `WingsAllocator` 与 OS 内存对账 | 已完成（W^X 内存对象加载，系统层面仍按整进程物理内存对账） |
| 5 | 公平调度与网络服务 | M:N 抢占调度、`send_after` 定时、`wings-runtime serve`（`stdio`/`--tcp`/`--http`） | 已完成 |
| 6 | 故障隔离、监控与监督 | 受管错误回滚未提交状态、`monitor` 退出通知、宿主有界重启强度控制与诊断快照 | 已完成 |
| 7 | 双平台业务与性能门禁 | 在 macOS AArch64 和 Linux x86-64 上分别与 BEAM 同机对照，Linux 使用硬 CPU 配额 | [Linux](benchmarks/linux.md) 四项通过；[共享 macOS](benchmarks/macos.md) 的 `hot-queue` 未通过。裸机长稳待验收。 |

暂不纳入 MVP：热代码升级、透明冬眠压缩、跨节点分布式集群、不可信第三方原生插件沙箱、完整 IDE 重构功能。

## 后续验证顺序

本仓库已完成的验证工具与回归项：
- **缩减反例重放**：`examples/standard/pbt.wings`、`examples/test-pbt-request-group.wings`、`wings-compiler`（`test_replay.rs`、`test_runner.rs`）与 `wings-sema`（`testsuite.rs`）已将缩减后的事件序列和失败不变量标识写入重放记录；`wings test --replay` 直接使用保存的事件回放并校验不变量分歧，无需真实网络或休眠（`crates/wings-compiler/tests/pbt_replay.rs`）。
- **真实 Actor 请求协调回归**：`examples/test-coordination.wings` 用真实 Actor 驱动 `race`、`any`、`all_settled`，覆盖受理前拒绝、同时完成、超时、主动取消与跨代迟到回复。
- **真实契约对照与增量选测回归**：`crates/wings-compiler/tests/api_contract_live.rs` 将 `wings api --format json` 与真实 HTTP 调用及签名变更对照；`crates/wings-compiler/tests/test_affected_e2e.rs` 将 `wings test --affected` 与冷启动全量结果对照；`scripts/measure_test_startup.py` 在 100 与 1,000 用例规模下分开统计构建和逐例启动耗时。
- **运行时、过载、一致性与工具链基准脚本**：`scripts/measure_app_soak.py` 对齐 `allocator_requested_bytes`、`requests_active`、`requests_ready`、`host_io_inflight` 并通过 `DrainReport` 核对真实排空；`scripts/measure_overload.py` 实测固定窗口与 `AskWindow` 的 live HTTP 过载对照；`scripts/verify_conformance.py` 将有界 BFS 对接到编译后 SUT 并支持分歧重放；`scripts/verify_external_packages.py` 强制校验 `pinned` 提交与归档摘要且不静默回退本地副本；`scripts/measure_toolchain_p1_9.py` 覆盖 10/100/500 模块编译与 LSP 延迟、混合负载 p99、Actor 退出清理与 `io.store` 写入测量；`scripts/measure_p2_kernel.py` 剖析 `io.store`（64 个键锁分片）、HTTP 待决回复扫描（`cli/serve/reactor/pending.rs`）与 Actor 退出请求清理。

尚未完成的验证与外部依赖项：

1. **TODO：外部包仓库远端发布与打标**。本地 `wings-http`（流式与 SSE）、`wings-web`、`wings-live`、`wings-sqlite`、`wings-journal`、`wings-json`、`wings-log`、`wings-metrics`、`wings-time`、`wings-url`、`wings-examples`、`wings-redis`、`wings-pg` 与 `wings-vscode` 均已对齐 Wings `0.0.7` 并通过 `scripts/verify_external_packages.py --mode pinned` 验收；后续需由维护者将相关提交推送并在远端 GitHub 仓库打标。
2. **TODO：独立上手验收**。请一位未读过编译器源码的开发者在干净机器上给 Rooms 增加人数上限，编写测试、部署并定位一次慢请求，记录需要维护者协助的步骤。自动化回归不能替代真实开发者的上手实验。
3. **TODO：生产形态长稳压测（2 小时 / 8 小时，P2.1）**。使用 `scripts/measure_app_soak.py` 在单进程内连续运行 30 分钟、2 小时与 8 小时，覆盖 [Rooms](examples/rooms.md)（含周期性入口故障重启）、[Agent](examples/agent.md)（`io.tcp` + `io.store` 轮换），以及流式 + 安全原语 + 存储混合场景（`io.tcp.listen` + `rand.bytes` + `config.get` + `sha256`/`hmac_sha256` + `wings-redis`），校验多次排空后文件描述符、槽位、堆与 RSS 无慢泄漏。
4. **TODO：Linux AArch64 实机与 CI 验收（P2.2）**。源码中的 `aarch64-unknown-linux-gnu` 目标门控与 `.github/workflows/release.yml` 的 `ubuntu-24.04-arm` 矩阵均已就位，待在真实 Linux ARM64 主机或 GitHub Actions `ubuntu-24.04-arm` runner 上执行一次完整原生构建、单测与 AOT 回归。
5. **TODO：基于实测瓶颈决定运行时数据结构改造**。`io.store` 已完成 64 键锁分片（`host/store.rs`）。先在目标硬件上采集 P1.2/P1.3/P1.9 与 `scripts/measure_p2_kernel.py` 剖析数据，确认瓶颈后再决定是否继续改写 HTTP 轮询结构（`cli/serve/reactor/pending.rs`）或 Actor 退出清理（`scheduler/requests.rs`）。
6. **TODO：长窗口对照与独占硬件验收**。在本机与有 CPU 配额的 Linux CI 上运行[配对测试](benchmarks/method.md)。有独占核心后先复测 [worker 扩展性](benchmarks/profiling.md)（1–16 worker，预热 30 秒、采样 60 秒、交替 5 对），不与共享环境数据混用。
7. **TODO：标杆真实应用 Dogfooding（P2.4）**。用 Wings 构建并自托管 1–2 个真实多模块服务（例如多租户 AI Agent / Webhook 任务编排网关，综合接入 `wings-web`、`wings-live`、`wings-http` SSE、`hmac_sha256` + `ct_eq` 验签、`config.get`、`rand.bytes`、`wings-pg` / `wings-redis` 与 `--drain-timeout-secs` 滚动发布），端到端检验高并发、高频 GC 与故障恢复边界。

## 主要风险与应对

1. **云端抖动与长稳验证**：共享 `macos-15` 环境存在宿主机调度抖动。短时 CI 结果不能替代独占裸机上预热 30 秒、采样 60 秒、交替重复 5 对的[长稳验收](benchmarks/method.md)。
2. **系统动态装载器元数据边界**：受管堆、栈池、邮箱、模块段跨度与全局 Rust 堆分配/碎片（`WingsAllocator`）已显式追踪，系统动态装载器（`dyld`/`ld.so`）内部结构通过 `native_memory_ledger` 与 OS 进程树 RSS / physical footprint / PSS 联合对账。
3. **专用语言迁移成本**：Wings 不透明复用任意 Rust 库。通过完善现代语法表达力、`wings-lsp` 即时诊断补全与开箱即用的 `--http` / `--tcp` JSON-RPC 服务模式降低试用门槛。

## 可靠性验证与语言契约

Rust 测试已覆盖优化前后的 GC 根、三级配额记账，以及任务取消或 Actor 退出时的资源清理。配额差分测试会把失败的操作序列自动缩减为最小复现子序列，并发测试在竞争、持有和跨线程释放阶段记录线程编号、分片编号、阶段与事件顺序；种子只能重放输入，不能重放线程调度。`specs/tla/` 中的 TLA+ 模型覆盖分片配额、调度器唤醒、`monitor` 和 `ask` 的生命周期，以及单账户配额活性：等待中的申请由请求方重试，在单个请求可容纳、持有者公平释放且各线程动作组弱公平的假设下，等待中的申请最终会获得额度。该活性模型不承诺持续竞争下的等待时间上限。手动运行 TLC 的结果仅适用于模型中的步骤、参数与公平性假设，不能证明 Rust 实现正确。
- **TODO：语言契约（P3，暂缓，未排期）**。先研究 Actor 状态不变量，再考虑函数的前置条件、后置条件和纯度约束。需明确哪些条件必须静态证明、运行时检查如何计入预算，以及检查失败如何影响[状态提交与副作用](actors/errors.md)。可选的 AnTT 离线实验仅验证一个问题：在无并发的三级账户模型中，预留被拒绝后，各级用量能否恢复到申请前的值。

## 其他工程里程碑

- **M1–M2**：已支持模块、函数、枚举、模式匹配、循环、监督树和持久化集合。语言还支持[元组与记录解构](language/records.md)、[字节帧](language/collections.md)、原始字符串、JSON 字面量和可空访问。
- 当前语言边界见[已知限制](contributing/limitations.md)。[函数](language/functions.md)与[集合](language/collections.md)分别列出已支持的用法和尚未排期的设计问题。
- **M3**：百万级 Actor 规模。已完成：Actor 能力字槽位扩到 21 位（单调度器最多 `2,097,152` 个 Actor）、`Slot` / `FastSlot` / `SlotPool` 全分段按需分配（并在 `wings-runtime serve` 暴露 `--actors`）且本机实测 `1,000,000` 个空闲 Actor；单 Actor 控制块与初始堆压缩（`FastSlot` 压到 16 B、`SharedMailboxInner` 压到 96 B 与按需 `AtomicPtr` 队列控制结构、`ActorExecState` 压到 24 B 且合并活跃/休眠堆指针与 `u8` owner、`AccountNode` 占 64 B、无堆 Actor 不创建 `AotHeap`、有堆 Actor 初始槽位缩至 `min(capacity, 2)` 且 `ShadowRoots`/`incoming` 按实际扩容增量扣费与休眠退账）；可回收分块链式无锁 MPSC 邮箱、单块 `spare_chunk` 复用与由每 worker 1,024 项热表支撑的[空闲分块回收](internals/mailboxes.md)；通过每线程缓存与有上限全局池实现的[信封载荷有界回收](internals/mailboxes.md)；支持 `ActorSpawnPolicy`（`SchedulerHandle::set_actor_policy`）及语言 `spawn` 有界子 Actor 默认配额；`max_timers` / `max_monitors` 纳入调度器配置；在途请求维护改为 O(1) 分片计数、就绪位图与支持早退精确移除的截止时间索引，不再全表扫描；spawn/退出准入拆分为两次单维原子预留避开运行时级互斥锁；模块级初始堆模板与休眠驻留（创建时每个有堆 Actor `235 B`，清空排空后 `532 B`）；以及配对的 `million-idle` BEAM 基准。
- **M5 及以后**：按实际需求独立评估 Idle 边界静态热更新与外部插件子进程池（Linux AArch64 目标已在源码和发布工作流接入，待 `ubuntu-24.04-arm` 实机/CI 验收）。

## 暂缓的工具链与应用选项（P2，满足启动条件后再排期）

- **TODO：文本与编解码。** 无填充 Base64URL（`to_base64url` / `from_base64url`）以及 `sha256` / `hmac_sha256` / `ct_eq` 已实现。多个解析器重复相同操作时，再确定 `split_once` 的返回类型与分隔符缺失行为，以及 `lines` 对 CRLF 和末尾换行的处理。
- **TODO：数值与通用包。** `float.floor`、`ceil`、`round` 与 `sqrt -> float?` 已实现。多个应用有相同需求时，优先在 Wings 包中验证单位换算、`Result` 辅助函数、`Set`、`Queue`、日期与重试逻辑。具体协议规则留在包内。
- **TODO：客户端生成与回环契约对照（P2，暂缓）**。`wings api --format json` 已支持导出应用契约并通过真实 HTTP 对照回归（`api_contract_live.rs`）。在独立包中生成 TypeScript 声明、类型化客户端与 OpenAPI 并在无 Socket 回环与真实 HTTP 间对照，待有真实客户端消费契约时再启动。源码库已有 `kind: lib` 包与 `wings init --lib`，不必新增原生 `--library` ABI。
- **TODO：增量 `check` 语义缓存（P2，暂缓）**。`scripts/measure_toolchain_p1_9.py` 已支持在 10/100/500 模块规模下测量冷启动、叶子逻辑修改与公开签名修改的编译及 LSP 延迟。按依赖失效的语义缓存（与原生产物缓存分开）待大型多包实测确认语义分析是主要开销后再设计。
- **TODO：共用存储与协议工具提取（暂缓）**。`examples/standard/coordination.wings` 与 `examples/test-coordination.wings` 已用真实 Actor 验证 `race`、`any` 与 `all_settled`，不引入运行时 Promise 模型。从 Agent 与流式示例提取共用的存储、异步测试、SSE 与 WebSocket 工具待出现第二个调用方时再进行。
- **TODO：有界活性检查（P2，暂缓）**。待 P1.4 模型对照稳定重放且实际出现等待或饥饿问题后再启动，结合公平性、资源上限与环境假设与 TLA+ 模型对照。
- **TODO：组合服务替身（P2，暂缓）**。待多个应用重复装配相同的时钟、内存存储与模拟网络服务 PID 时再抽象。
- **TODO：源码查询工具（P2，暂缓）**。待处理器摘要稳定且需要跨入口的 CLI/编辑器公开符号、签名、副作用与能力查询时再排期。
- **TODO：多核扩展与活跃业务内存基线（P2，暂缓）**。1–16 worker 多核扩展需在独占核心与可重复负载下测量；活跃业务内存分测（标量、Map/定时器、突发后休眠 Actor 与 TLS 连接）待 P1.2 取得可比长稳基线后开展。
- **TODO：语言扩展、多应用共享调度器与独立 `wings lint`（P2，暂缓）**。`protocol` 方法约束、错误转换、跨模块泛型推导或集合操作仅在真实应用出现可复现表达限制时评估，且优先用库解决；多应用共享调度器与独立 `wings lint` 命令继续暂缓，直到独立运行时或 `wings check --deny-warnings` 确实不足。
- **TODO：租户级只读快照（`persistent_term` 类能力，P2，暂缓）**。共享值的生命周期与退账已验证；待真实应用存在大量读者、更新很少的配置、路由表或字典，且实测现有 `SharedBytes` / `SharedScalarMap` 消息分发或重复持有成本影响应用目标时再启动。按租户隔离并分别授权读取与发布，完整构建新版本并通过配额检查后再原子替换，限制新旧版本共存内存，旧读者释放后再回收并退账。
- **TODO：用 Wings 包实现分片 KV（P2，暂缓）**。待真实应用需要多 Actor 频繁读写同一批键、单个状态 Actor 的邮箱积压或请求 p99 已成为瓶颈且请求可按键独立处理时再启动。按键路由到固定数量的分片 Actor（各分片独占本地 Map），明确同键操作顺序、分片容量、队列满返回值与重启后数据语义，并在同一资源预算下对比单 Actor 与多分片的吞吐、p99 和内存。
