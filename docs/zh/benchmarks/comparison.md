---
order: 6
---

# 多运行时对比

本页对比 **Wings VM**、**BEAM（Erlang/OTP）**、**Go**、**Node.js** 与 **Bun** 在并发模型、垃圾回收、吞吐延迟与内存密度上的差异，并记录一组本机同口径探测数据。

> [!NOTE]
> 仓库内只有 Wings 与 BEAM 的四组场景纳入了双平台 CI 配对门禁（见[评测方法](method.md)、[Linux 结果](linux.md)与[macOS 结果](macos.md)）。下文包含 Go、Node.js 与 Bun 的数据为单机回环探测，用于直观分析运行时特性，不作为跨平台发布门禁。

## 运行时机制与内存模型

| 维度 | Wings VM | BEAM（Erlang/OTP） | Go | Node.js（V8） | Bun（JavaScriptCore） |
|---|---|---|---|---|---|
| **执行方式** | LLVM AOT 原生机器码 + Rust 运行时 | 字节码 + BeamAsm JIT | AOT 原生机器码 | V8 多层 JIT | JSC 多层 JIT + Zig 原生模块 |
| **并发与隔离** | M:N 抢占式 Actor（safepoint + 原子预算），复用栈池，无共享可变状态 | M:N 抢占式进程（reduction 计数），严格隔离，无共享可变状态 | M:N 抢占式 Goroutine，共享堆内存 + channel/锁 | 单线程事件循环（libuv）；多核需 Worker/多进程 | 单线程事件循环（Zig）；多核需 Worker/多进程 |
| **GC 影响范围** | 单 Actor 精确非移动 GC，无全局停顿 | 单进程分代复制 GC，无全局停顿 | 全局并发三色标记 GC，大堆时扫描与写屏障占用 CPU | 单 Isolate 全局分代 GC，大堆 Full GC 抖动明显 | 单 VM 全局并发 GC，停顿通常短于 V8，仍共享整进程堆 |
| **空载基线 RSS** | 极低（约 `3 MiB`） | 中高（约 `60–70 MiB`） | 低（约 `10–15 MiB`） | 较高（约 `45–55 MiB`） | 较低（约 `15–25 MiB`） |
| **十万级实体内存** | 极低（空闲标量 Actor 约 `515–560 B`，无常驻栈） | 低（每进程约 `2.5–3.1 KiB`） | 中（每 Goroutine 常驻 `2 KiB` 初始栈，合计约 `2.8 KiB`） | 普通 JS 对象约 `575 B`（无隔离）；Worker 隔离为几十 MiB/个 | 普通 JS 对象约 `240 B`（无隔离）；Worker 隔离为几十 MiB/个 |
| **资源配额与隔离** | `VM -> Tenant -> Process` 三级分配前准入与退出全额退账 | 支持单进程 `max_heap_size`，无原生三级账本 | 进程级 `GOMEMLIMIT`，无租户/实体硬准入 | Isolate 级 `--max-old-space-size` | 进程级内存限制，无细粒度租户配额 |

## 本机 HTTP/1.1 有状态计数器探测

**环境与口径**：macOS Apple Silicon，回环地址 `127.0.0.1`，压测工具 `oha 1.6.0`。16 条 HTTP/1.1 Keep-Alive 并发连接向 `POST /inc` 发送 `[1]`，各服务串行累加计数器并返回 `{"reply":N}`。每项先 1 秒预热，再采样 3 秒，全部 100% HTTP 200。

- **Wings**：`wings-vm serve --http-mode local --workers 1`（release 构建，`examples/counter.wings`）。
- **Bun**：`1.4.5`，`Bun.serve` + `req.json()`。
- **Go**：`1.27.2`，标准库 `net/http` + `encoding/json` + `sync.Mutex`。
- **Node.js**：`v24.5.0`，`node:http` + `JSON.parse`。
- **BEAM**：`Erlang/OTP 29`，单个状态进程 + 极简 `gen_tcp` HTTP/1.1 解析（未引入 Cowboy）。

| 运行时 | 吞吐（RPS） | 延迟 p50 | 延迟 p99 | 空载 RSS | 压测峰值 RSS |
|---|---:|---:|---:|---:|---:|
| **Wings**（`local`, 1 worker） | **155,858/s** | **0.092 ms** | **0.239 ms** | **3.23 MiB** | **3.38 MiB** |
| **Bun**（`1.4.5`） | 136,409/s | 0.106 ms | 0.264 ms | 17.39 MiB | 43.25 MiB |
| **Go**（`1.27.2`） | 111,993/s | 0.107 ms | 0.701 ms | 10.88 MiB | 23.17 MiB |
| **Node.js**（`v24.5.0`） | 88,272/s | 0.155 ms | 0.381 ms | 48.20 MiB | 96.58 MiB |
| **BEAM**（`OTP 29`） | 69,651/s | 0.221 ms | 0.459 ms | 67.28 MiB | 163.59 MiB |

在持续 15.5 万 RPS 压测下，Wings 峰值 RSS 仅比空载增长 `0.15 MiB`（`3.23 -> 3.38 MiB`），得益于固定槽位连接索引、借用切片 JSON 解码与单 Actor 小堆。其余四个运行时在高频短请求下均出现明显的堆与缓冲区扩张。

## 本机 10 万有状态实体内存探测

**环境与口径**：同一台 Apple Silicon 机器，进程内常驻 `100,000` 个计数器状态，稳定后采集整进程 RSS。

| 运行时与模型 | 独立调度与隔离 | 整进程 RSS | 折合单实体开销 |
|---|---|---:|---:|
| **Wings**（`scheduler_sparse`，100k Actor） | 有（独立邮箱、独立 GC、可抢占） | **55.47 MiB** | **约 515 B**（堆增量，创建约 `209 ns/个`） |
| **Go**（100k Goroutine + channel） | 半隔离（独立栈，共享堆内存） | 279.00 MiB | 约 2.8 KiB（常驻初始栈） |
| **BEAM**（100k Erlang 进程） | 有（独立邮箱、独立 GC、可抢占） | 310.75 MiB | 约 3.1 KiB |
| *Bun*（100k 普通 JS 对象，无隔离对照） | *无（共享单线程堆）* | *23.64 MiB* | *约 240 B* |
| *Node.js*（100k 普通 JS 对象，无隔离对照） | *无（共享单线程堆）* | *56.25 MiB* | *约 575 B* |

在具备独立执行与调度单元的模型中，Wings 的内存占用约为 Go Goroutine 的 `1/5`、BEAM 进程的 `1/5.6`（空闲 Actor 不持有常驻调用栈，执行时从栈池按需借用；更多百万级密度与激活回落测量见[内存与 Actor 密度](memory.md)）。Node.js 与 Bun 仅在共享单线程堆内以普通对象存放数据时占用更低，但不具备独立故障域、抢占调度或单实体 GC 隔离。

## 适用边界与选型参考

- **对比 BEAM**：Wings 保留了隔离 Actor、独立 GC、抢占调度与监督树模型，在 Linux 硬配额 CI 配对测试中取得了更低的尾延迟（`hot-queue` p99 `4.39 µs` vs `9.73 µs`）、约 `0.28–0.43×` 的进程树内存，以及约 `36×` 的 CPU 密集型计算吞吐（见 [Linux 结果](linux.md)）。但 BEAM 拥有成熟的分布式集群、热代码升级与庞大生态。
- **对比 Go**：对于无状态 API、重度第三方生态集成或需要共享可变大内存结构的计算服务，Go 的原生吞吐与工程生态更具优势；当系统需要十万级以上隔离有状态实体、无全局 GC 停顿以及租户级硬内存准入时，Wings 的隔离模型与单实体密度更占优势。
- **对比 Node.js / Bun**：Node.js 与 Bun 适合 I/O 编排、快速 Web 开发与前端同构生态，Bun 在启动速度和内置 HTTP 吞吐上明显快于 Node.js；但在 CPU 计算与低延迟请求混跑、多核高密度有状态服务以及严格内存上限场景下，单线程事件循环容易互相阻塞，而多进程扩核会让基线内存线性放大。
