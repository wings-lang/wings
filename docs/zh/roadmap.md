# 风险与里程碑

[English](../roadmap.md) | **简体中文** · [返回概览](../../README.zh-CN.md) · [产品定位](product.md) · [架构设计](architecture.md) · [评测与验收](evaluation.md)

## 演进原则

项目处于 `0.0.x` 早期阶段，**不保留任何历史兼容包袱**：语言语法、内置 API、IR、受管 C ABI、产物清单与宿主 Rust 接口均可直接做破坏性调整，以最快速度收敛架构与性能目标。在 `0.0.x` 期间，`SCALAR_ABI_VERSION` 仅作为编译产物与运行时之间的二进制布局校验号递增以防止误加载；受管 C ABI 的正式定版与版本号重置为 `v1` 将统一留到 `0.1.0` 阶段处理。

## 开发者预览计划（M4）

先用 Wings Rooms 实时房间服务验证多会话隔离和路由，再用 AI Agent 会话编排验证异步 I/O 和故障恢复。以下是计划目标，尚未完成验收。

| 目标版本 | 工作重点 | 验收标准 |
|---|---|---|
| `0.0.5` | 真实业务工程 | 内存版 Wings Rooms 可通过 HTTP 创建房间、加入、退出和查询成员，不同房间的状态相互隔离。 |
| `0.0.6` | 业务可靠性 | 重连后按业务 ID 路由到原会话，空闲会话可回收；邮箱满时可返回繁忙，入口 Actor 故障后能重启并更新就绪状态。 |
| `0.0.7` | 外部异步 I/O | AI Agent 通过异步宿主调用访问真实 HTTP 服务，能编解码 JSON、关联请求与回复，并处理超时和取消。 |
| `0.0.8` | 状态恢复 | 进程重启后能从快照和事件恢复业务状态，重复提交同一请求不会重复执行已完成的操作。 |
| `0.0.9` | 应用测试与部署 | 两个项目均可通过网关部署，能按请求 ID 查询日志，并可重复运行端到端测试和业务负载测试。 |
| `0.0.10` | 开发者预览 | 至少两个完整可运行的真实项目 |

每个项目都应能按说明独立构建、启动，并通过端到端测试验证主要业务流程和至少一种故障恢复路径。

## MVP 七项技术切片进度

第 1–6 项验证编译和运行时功能，第 7 项验证双平台性能与内存。通过这些技术门禁不代表已满足开发者预览的业务验收标准。

| 序号 | 技术切片 | 核心验收要求 | 当前状态 |
|---|---|---|---|
| 1 | 同线程活栈让出与恢复 | 强制检查点挂起恢复、保留原生栈与活跃值、取消/丢弃不跨 ABI unwind | 已完成 |
| 2 | 受管执行与语言基础 | 精确 CFG shadow stack、原生栈界检查、分支/循环/有界递归、双平台唤醒 | 已完成 |
| 3 | 多进程与有界邮箱 | `spawn`、单向发送、异步 `ask` 回复与超时、单发送者 FIFO、配额显式背压（`resource_exhausted`） | 已完成 |
| 4 | 业务值、GC 与三级账本 | `str`/`bytes`/`[int]`/具名 `struct`、可空 `pid<Actor>`、分块精确 GC、三级预留 + `WingsAllocator` 与 OS 内存对账 | 已完成（W^X 内存对象加载，系统层面仍按整进程物理内存对账） |
| 5 | 公平调度与网络服务 | M:N 抢占调度、`send_after` 定时、`wings-vm serve`（`stdio`/`--tcp`/`--http`） | 已完成 |
| 6 | 故障隔离、监控与监督 | 受管错误回滚未提交状态、`monitor` 退出通知、宿主有界重启强度控制与诊断快照 | 已完成 |
| 7 | 双平台业务与性能门禁 | macOS AArch64 与 Linux x86-64 同机对照 BEAM，在硬 CPU 配额下同时验收吞吐与内存优势 | **配对 CI 门禁已通过**（裸金属 30s/60s 长稳与 hot-queue 微秒级进一步压缩持续推进） |

暂不纳入 MVP：热代码升级、透明冬眠压缩、跨节点分布式集群、不可信第三方原生插件沙箱、完整 IDE 重构功能。

## 主要风险与应对

1. **云端共享 Runner 抖动与裸金属长稳覆盖**：通过无锁 epoch `FastSlot`、扁平堆池、FBIP 原地 `Bytes` 更新、寄存器传参 ABI、批处理 `DirectBatchContext` 复用与 ARM64 Dekker 唤醒配对，Linux `cgroup v2` 下 `hot-queue` 服务 p99 已降至约 `4.0 µs`（BEAM 约 `5.7 µs`，`mixed-4k` 约 `3.6 µs` vs `5.4 µs`），本机 Apple Silicon 上 `hot-queue` 服务 p99 亦降至约 `5.4 µs`（BEAM 约 `14.5 µs`），原先的 macOS 裸金属热点队列尾延迟差距已反超；但共享虚拟化 `macos-15` 云端 runner（3 vCPU）仍存在宿主机调度抖动，权威长稳验收仍依赖独占裸金属 30s/60s 五对脚本。
2. **系统动态装载器元数据边界**：受管堆、栈池、邮箱、模块段跨度与全局 Rust 堆分配/碎片（`WingsAllocator`）已显式追踪，系统动态装载器（`dyld`/`ld.so`）内部结构通过 `native_memory_ledger` 与 OS 进程树 RSS / physical footprint / PSS 联合对账。
3. **专用语言迁移成本**：`wings-lang` 不透明复用任意 Rust 库。通过完善现代语法表达力、`wings-lsp` 即时诊断补全与开箱即用的 `--http` / `--tcp` JSON-RPC 服务模式降低试用门槛。

## 其他工程里程碑

- **M1–M2**：语言与运行时重构已完成：跨文件 `pub`/`import` 模块、顶层 `const`/`type` 别名与 `fn`/`pub fn`、代数枚举 `enum`、统一模式树（`match` / `if let` / `let ... else`、递归列表/或模式/守卫）、`return`/`break`/`continue`、`on down` 与 `req?` 回调上下文、参数化 `spawn Actor(args...)`、跨 Actor 泛型列表 `[T]`、声明式 `supervisor` 监督树、Actor 内持久化 `map<K, V>`、`bytes` 切片拼接与位运算均已落地；后续继续推进独占裸金属主机 30s/60s 长稳基准回归及暂缓语法糖（元组、`protocol`、`float`、原始字符串）。
- **M3**：百万级 Actor 规模。已完成：Actor 能力字槽位扩到 21 位（单调度器最多 `2,097,152` 个 Actor）、`Slot` / `FastSlot` / `SlotPool` 全分段按需分配（并在 `wings-vm serve` 暴露 `--actors`）且本机实测 `1,000,000` 个空闲 Actor；单 Actor 控制块与初始堆压缩（`FastSlot` 压到 16 B、`SharedMailboxInner` 压到 `<= 384 B`、`ActorExecState` owner 改 `u8`、进程 `AccountNode` 去缓存行填充、无堆 Actor 不创建 `AotHeap`、有堆 Actor 初始槽位缩至 `min(capacity, 2)` 且 `ShadowRoots`/`incoming` 按实际扩容增量扣费与休眠退账）；可回收分块链式无锁 MPSC 邮箱与单块 `spare_chunk` 复用（突发块随消费即时释放退账，空闲时连同常驻执行快照一并释放）；支持 `ActorSpawnPolicy`（`SchedulerHandle::set_actor_policy`）及语言 `spawn` 有界子 Actor 默认配额；`max_timers` / `max_monitors` 纳入调度器配置；在途请求维护改为 O(1) 分片计数、就绪位图与支持早退精确移除的截止时间索引，不再全表扫描；spawn/退出准入拆分为两次单维原子预留避开 VM 级互斥锁。后续：`AotHeap` / `RecordHeap` / `ShadowRoots` 面向 `288 B` 有堆 Actor 目标的结构性压缩，以及与 BEAM 配对的 `million-idle` 基准。
- **M5 及以后**：按实际需求独立评估 Idle 边界静态热更新、Linux AArch64 支持与外部插件子进程池。
