---
order: 4
---

# 内存与 Actor 密度

本机 Apple M3 Pro，release，2 个 worker，取 5 次测量的中位数。堆增量按 `WingsAllocator` 可用字节计算，不是 RSS 或预留配额。

## 空闲标量 Actor

| 标量 Actor 数 | 刚创建，B/Actor | 激活后休眠，B/Actor | 创建耗时，ns/Actor |
|---|---:|---:|---:|
| 100,000 | 228 | 321（10 轮）/ 308（1 轮） | 157 |
| 1,000,000 | 228 | 308（1 轮） | 163 |

`scheduler_sparse` 在分配 PID 数组后记录基线。全量激活每轮向所有 Actor 分批发送 `get`，每批 32 个，排空后采样。百万空闲 Actor 不等于百万在线连接。

```bash
target/release/wings build examples/counter.wings -o target/counter
target/release/examples/scheduler_sparse --trusted target/counter 1000000
target/release/examples/scheduler_sparse --trusted target/counter 100000 --activate-all 10
```

`scripts/beam_million_idle.escript` 创建同等数量的空闲 BEAM 进程，报告 `erlang:memory(total)` 与 `erlang:memory(processes)` 的增量。本机 Apple M3 Pro 上 1,000,000 个 Actor 的一次测量：

| 运行时 | 空闲 Actor 数 | Bytes/Actor | 口径 |
|---|---:|---:|---|
| Wings | 1,000,000 | 228 | `WingsAllocator` 堆增量（`scheduler_sparse`） |
| BEAM，OTP 29 | 1,000,000 | 2,690 | `erlang:memory(total)` 增量 |

```bash
escript scripts/beam_million_idle.escript 1000000
```

Wings 创建后的进程 RSS 为 249 B/Actor。BEAM 数值是 VM 总内存增量。以上是单次本机测量，不是配对验收。

## 固定额度下的容量

运行时和租户各限 64 MiB，每个进程上限 4 MiB，调度器最多 10 万个槽位。先预留 1 MiB，再创建到首次配额拒绝，释放预留后分批唤醒。首投延迟从提交到宿主读到回复，每批 32 个，只统计该阶段首次唤醒的 Actor。RSS 是整进程驻留量，堆增量不含 PID 数组。

| 已唤醒比例 | Actor 总数 | 堆 B/Actor | RSS (MiB) | 首投 p99 (µs) | 首投 p99.9 (µs) |
|---:|---:|---:|---:|---:|---:|
| 0% | 47,090 | 244 | 14.73 | N/A | N/A |
| 1% | 47,090 | 245 | 15.05 | 32.2 | 34.5 |
| 10% | 47,090 | 252 | 15.41 | 12.1 | 13.8 |
| 100% | 47,090 | 324 | 18.98 | 12.3 | 15.0 |

相同预算下，创建时预扣预取缓冲的对照组可唤醒 29,952 个 Actor。按需预取和延迟创建队列后，容量增加 57.2%。代价是队列控制结构首次投递后常驻：10 万个 Actor 全量激活 10 轮后，每个占 337 B，对照组为 309 B。

```bash
target/release/examples/scheduler_sparse --trusted target/counter --capacity
```

## 有堆 Actor

`scheduler_heap_memory` 测量 4,096 个含 `str`、`[int]`、`map<int, str>` 状态的 Actor，每组连续执行 8 轮突发。在共享 Apple M3 Pro 上运行 release 构建，预热 1 组后取 5 组中位数。堆增量含 PID 数组和延迟样本，每组退出时运行时记账均归零。

| 创建时 | 突发后 | 清空并排空后 | 增量回收率 | 再唤醒 p99 |
|---:|---:|---:|---:|---:|
| 235 B/Actor | 2,675 B/Actor | 532 B/Actor | 87.8% | 11.4 µs |

无参数的引用状态 Actor 在首次激活前共享模块级初始堆模板。因此“创建时”一列只包含 Actor 与邮箱元数据以及一份共享模板；首次激活时按预留额度为每个 Actor 物化独立堆。

`scheduler_sparse --breakdown` 在本机 Apple M3 Pro 上按 0%、1%、10%、50%、100% 分档激活、排空并调用 `trim_idle`，分别拆分活动邮箱（`ActiveMailbox`）、队列块、预取 stash 与私有堆的常驻字节，并测量干净再次唤醒延迟：

- **100,000 标量 Actor**（`counter.wings`）：0%–100% 激活并 `trim_idle` 后总堆由 `228.1` 增至 `308.1 B/Actor`，`+80.0 B/Actor` 净增量全部来自 `ActiveMailbox`（`8.00 MB`），队列块与预取 stash 均归 `0 B`（未 `trim_idle` 前滞留 `1,262` 个队列块、占 `6.8 B/Actor`）。100% 激活后的干净再次唤醒 p99 为 `16.8 µs`（1%/10%/50% 为 `11.5 / 33.3 / 14.8 µs`）。
- **10,000 有堆 Actor**（`heap-actor-probe.wings`，单轮突发 + 清空 + `trim_idle`）：100% 激活并 `trim_idle` 后 10,000 个 Actor 全部经 `hibernate + park` 压缩为 `DormantHeap`（`0` 个物化堆），无探针总堆由 `225.2` 增至 `452.5 B/Actor`（净增 `+227.3 B/Actor`：活动邮箱 `80 B`、队列块 `0 B`、休眠私有堆约 `147 B/Actor`，其中 `DormantHeap` 占 `144 B`；修复前未休眠时总堆为 `1,380.5 B/Actor`、物化私有堆约 `1,075 B/Actor`），RSS 由 `19.10` 降至 `14.63 MB`，100% 干净再次唤醒 p99 为 `14.2 µs`（p99.9 `16.3 µs`）。

```bash
target/release/wings build examples/heap-actor-probe.wings -o target/heap-actor-probe
target/release/examples/scheduler_heap_memory --trusted target/heap-actor-probe 4096 8
target/release/examples/scheduler_sparse --trusted target/counter --breakdown 100000
target/release/examples/scheduler_sparse --trusted target/heap-actor-probe --breakdown 10000
```

## 应用长期运行时的内存

`scripts/measure_app_soak.py` 在单个运行时进程上对 [Rooms](../examples/rooms.md) 与 [Agent](../examples/agent.md) 施加有界稳态业务负载，每轮结束后轮询 `/metrics` 至排空并校验退出时的 `DrainReport`。本机 Apple M3 Pro release 运行结果（`--workers 2`，5 轮排空）：

- **Rooms（30 分钟，60 秒预热 + 5 × 6 分钟，8 存活房间，20 RPS）**：`passed = true`，完成 `36,040` 次业务校验请求（`0` 错误，运行时完成 `72,128` 条消息）。在 9 存活 Actor / 8 存活房间的 5 轮排空基线中，`allocator_usable_bytes` 由 `434.2 KB` 变化至 `440.8 KB`（预热后净增 `+1.1%`，低水位 `+0.73%`），RSS 由 `4.66 MiB` 变化至 `4.88 MiB`（`+2.3%`），5 轮请求 p99 均稳定在 `2.233 ms`。
- **Agent（60 秒 5 轮排空探针，6 次完整 open→create→read→delete→close 周期/秒）**：`passed = true`，完成 `369` 个完整会话生命周期（`0` 错误，运行时完成 `28,640` 条消息）。在 1 存活 Actor / 0 存活会话的 5 轮排空基线中，`allocator_usable_bytes` 收敛于 `718.7 KB`（低水位 `+1.24%`），RSS 稳定于 `6.94–6.95 MiB`（低水位 `0.0%`），完整周期 p99 为 `121.7–134.6 ms`，退出 `DrainReport` 全项归零。

**TODO：** 补跑 [Agent](../examples/agent.md) 的完整无中断 30 分钟采样，并将 [Rooms](../examples/rooms.md) 与 [Agent](../examples/agent.md) 延长至 2 小时和 8 小时。反复重启单独测试，避免进程退出掩盖增长。

## 跨 Actor 传递与本地 map

`scheduler_transfer` 预热 1 轮后测 32 轮。每轮向 1,000 个接收方扇出并等待全部回执；本地 `map` 每轮对 128 个键执行 1,000 次更新。

| 负载 | 墙钟 µs/次 | 分配次数/次 | 分配 B/次 | 复制 B/次 |
|---|---:|---:|---:|---:|
| 标量对照 | 0.857 | 0.25 | 206 | 0 |
| `bytes`，64 KiB | 0.982 | 0.38 | 210 | 0 |
| `str`，64 KiB | 0.942 | 0.38 | 210 | 0 |
| `json`，10 B | 0.937 | 0.26 | 207 | 0 |
| `json`，32,770 B | 0.959 | 0.33 | 209 | 0 |
| `[int]`，遍历 32 项 | 1.119 | 1.26 | 221 | 0 |
| 本地 `map` 更新 | 0.274 | 2.12 | 851 | 0 |
| `map` 更新并读取旧快照 | 0.361 | 2.25 | 907 | 0 |

JSON 组重复发送同一份规范化文档，首次转为不可变共享存储发生在预热阶段。快照组在每次更新前后都读取旧值，核对其不变，耗时包含两次读取。

盒装信封载荷通过每线程 64 项缓存和带上限的全局池回收原始分配（单段共享 bytes 与共享 int 列表 1,024 项，byte/list 载荷 512 项，组合载荷 256 项）。载荷内容在缓存前原地析构，立即释放 `Arc` 句柄与配额预留，只保留分配块本身。单段共享 `bytes`、`str`、`json` 与 `[int]` 传递现与标量对照相差约 4 B/次以内。

墙钟耗时为 `elapsed_ns / operations`，含回执和宿主轮询。另用 `transfer-probe` 统计 Rust 分配、载荷复制与堆槽探针计数，不含预热和网络编码。探针模式需要同时用 `transfer-probe` 构建编译器和运行时，并用该编译器重新构建原生模块：编译器特性在模块生成代码中写入内联 donor 复用计数，运行时特性负责汇总。`gc_count` / `gc_p99_upper_ns` 是调度器 `gc_pause` 直方图样本，每次受管 GC 入口记录一次（含未回收任何槽或提前退出的 minor 尝试）。`slot_gc_count` / `slot_gc_minor_count` / `slot_gc_full_count` 及存活/回收槽总量来自堆槽探针，记录每次完成的堆收集：未回收任何槽的 minor 尝试后继续执行 full 时会分别记录一次 minor 与一次 full，空闲 Actor 休眠等受管 GC 入口之外的收集也会计入，因此 `slot_gc_count` 可能大于 `gc_count`。槽级 GC 工作看槽探针计数，调度器可见的受管停顿看 `gc_count`。

```bash
cargo build --release --locked -p wings-compiler --bin wings
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe
cargo run --release --locked -p wings-runtime --example scheduler_transfer -- --trusted target/transfer-probe 32
cargo build --release --locked -p wings-compiler --bin wings --features transfer-probe
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe-probe
cargo run --release --locked -p wings-runtime --features transfer-probe \
  --example scheduler_transfer -- --trusted target/transfer-probe-probe 32
```

### Map 首次写入与嵌套 `[int]` 扇出探针

同一台 Apple M3 Pro 的 release 专项探针进一步拆分了单消息 Map 写入与跨 Actor 嵌套列表扇出成本：

- **Map 首次写入（`examples/map-first-write-probe.wings` + `scheduler_map_first_write`，128 键预填，每消息更新 1 / 8 / 1,000 次）**：
  - 标量 `map<int, int>` 每条消息仅重建一次根（根重建率 `100% / 12.5% / 0.1%`，节点分配 `405.2 / 217.8 / 4.5 B/次`，1,000 次更新干净 CPU `62.4 ns/次`）。
  - 字符串键（`map<str, int>`）与引用值（`map<int, Pair>`、`map<int, str>`）在唯一所有权与年轻代守卫下同样走原地更新路径：`inplace_unsupported` 均归 `0%`，8 次更新根重建率降至 `12.5%`，1,000 次更新原地命中率达 `99.2% / 99.6% / 99.2%`，总分配由 `403.5–423.6` 降至 `22.5–42.5 B/次`（`-89.5% ~ -94.7%`）；无探针 1,000 次更新干净 CPU 为 `map<int, Pair> 108.3 ns/次`、`map<int, str> 529.1 ns/次`、`map<str, int> 575.5 ns/次`（改前分别为 `365.8 / 806.3 / 880.6 ns/次`）。
- **扇出消息复制（`examples/fanout-copy-probe.wings` + `scheduler_fanout_copy`，1 / 100 / 1,000 路扇出，单 worker 拆分收发 CPU）**：
  - 顶层 `[int]`（32 / 64 项）、记录内 `[int]`（64 项）与嵌套 `[[int]]`（`1×32`、`1×64`、`4×64`）在全部扇出宽度下均通过 `SharedIntList` 零复制共享（载荷复制字节全部为 `0 B`；短列表 `< 4` 及大缓冲小尾切片 `< 50%` 仍走复制）。
  - 1,000 路扇出下，嵌套 `1×64` 分配由 `11,213` 降至 `2,249.8 B/投递`（`-80.0%`），无探针总 CPU `3,000 ns/投递`（改前 `5,218 ns`）；`4×64` 分配由 `39,869` 降至 `3,096.3 B/投递`（`-92.2%`），无探针总 CPU `6,537 ns/投递`（改前 `14,969 ns`，`-56.3%`），退出时运行时记账均归零。

## 执行路径与协程栈池

`scheduler_exec_paths` 在本机 Apple M3 Pro（release）上分别统计直跑命中率、抢占挂起、裸协程切换 CPU、栈池实际 OS 驻留与配额拒绝：

- **256 KiB `corosensei` 裸往返切换（200 万轮，干净）**：`~2–3 ns` CPU/往返。
- **短标量 handler（`counter.wings` `inc`，10,000 次）**：直跑命中率 `100%`（`10,000/10,000`），0 挂起、0 新建栈槽、OS footprint 增量 `0 B`，墙钟 `1.16 µs/次`。
- **长循环与心跳混跑（`beam-fairness.wings`，8 Actor × 4 次 `cpu` + 400 次 `pulse` 心跳，2 worker）**：直跑命中率 `92.6%`（400 次心跳直跑、32 次 `cpu` 走协程），抢占挂起与恢复各 `3,424` 次，仅新建 `8` 个栈槽（缓存命中 `24` 次，虚拟预留峰值 `2.13 MiB`，实际 OS footprint 增量 `272–288 KiB`），干净心跳 p99 `3.5–7.6 µs`。
- **高在途 `.ask` 扇出（`ask-load.wings`，2,000 并发 ask）**：采样峰值约 `1,900–1,980` 个同时在途请求仅新建 `4` 个栈槽（OS footprint 增量 `1.20–1.22 MiB`），证明等待回复的在途请求不占用协程栈；扩展 `DirectSummary` 支持有界字面量、标量转换、标量键 Map 查询与精确 `max(then, else)` 分支上界后，全部 `2,000` 次 `on reply completed` 命中直跑，总直跑率由 `1.47%` 升至 `50.61%`（栈缓存命中减半至 `2,006` 次）。
- **紧配额栈拒绝（`beam-fairness.wings`，8 并发 `cpu`，租户余量 600 KiB）**：上限为 `2` 个栈槽，记录 `2,568` 次 `stack_quota_rejections`，随着槽位复用（缓存命中 `6` 次）全部 `8/8` 正常完成，退出退账归 `0 B`。

## 指标与在途请求

- **抓取开销与在途 `.ask` 探针（本机 Apple M3 Pro，release，单次有界运行）**：
  - `scheduler_metrics`（1,000 至 1,000,000 个空闲 Actor，外加一条闭环请求流，各 3 s 有/无 1 kHz `metrics()` 抓取）：抓取 p50 约 `1.5 µs`，两个窗口的请求服务 p99 均约 `23 µs`。每秒一次的精确邮箱扫描在 1,000,000 个 Actor 时最长约 `94 ms`，只占用抓取线程。
  - 另一次 `scheduler_asks` 测量使用 `16,384` 槽请求表，每个场景均完成 16,000 次 ask。延迟回复场景同时在途的采样峰值为 `5,809` 个。此前单账户 `2,047` 的上限已取消（见[配置与限制](../applications/limits.md)）。

上述 94 ms 是抓取线程的扫描耗时，不是 `drain()` 延迟。`drain()` 需要精确计数时只检查邮箱已激活的存活槽位。对照排空耗时时，应同时报告有多少 Actor 收到过消息。

## 过载时的请求准入

10 个调用方各收到 200 项工作，向各自的子 Actor 发起 `ask`，每项循环 40,000 次，超时 5 ms。窗口限制每个调用方同时发出的请求数，超过窗口的工作在发送前直接拒绝。子队列末尾的确认消息证明已投递工作全部执行完毕。排空从所有调用方返回发出数量开始计时，不是超时响应延迟。另一租户使用独立的单 worker 调度器发起短请求。各列为 5 轮中位数。

| 窗口 | 按时完成 | 拒绝 | 超时 | 排空 (ms) | 另一租户 p99 (µs) |
|---:|---:|---:|---:|---:|---:|
| 200 | 134 | 0 | 1,866 | 74.23 | 30.2 |
| 24 | 150 | 1,760 | 90 | 8.22 | 20.3 |
| 16 | 148 | 1,840 | 12 | 6.13 | 21.8 |
| 12 | 120 | 1,880 | 0 | 5.08 | 17.0 |

窗口 12 虽然没有超时，按时完成数也更少。窗口属于调用方策略，不是运行时默认值。已投递的工作不会因超时而撤回。各组采样窗口较短，不能据此推断硬 CPU 隔离。

```bash
target/release/wings build examples/ask-load.wings -o target/ask-load
target/release/examples/scheduler_asks --trusted target/ask-load 2000 24
```
