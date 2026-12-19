---
order: 4
---

# 内存与 Actor 密度

本机 Apple M3 Pro，release，2 个 worker，取 5 次测量的中位数。堆增量按 `WingsAllocator` 可用字节计算，不是 RSS 或预留配额。

## 空闲标量 Actor

| 标量 Actor 数 | 刚创建，B/Actor | 激活 10 轮再空闲，B/Actor | 创建耗时，ns/Actor |
|---|---:|---:|---:|
| 100,000 | 315 | 317 | 206 |
| 1,000,000 | 316 | 未测 | 210 |

`scheduler_sparse` 在分配 PID 数组后记录基线。全量激活每轮向所有 Actor 分批发送 `get`，每批 32 个，排空后采样。百万空闲 Actor 不等于百万在线连接，该规模未与 BEAM 配对。

```bash
target/release/wings build examples/counter.wings -o target/counter
target/release/examples/scheduler_sparse --trusted target/counter 1000000
target/release/examples/scheduler_sparse --trusted target/counter 100000 --activate-all 10
```

## 有堆 Actor

`scheduler_heap_memory` 测量 4,096 个含 `str`、`[int]`、`map<int, str>` 状态的 Actor，每组连续执行 8 轮突发。在共享 Apple M3 Pro 上运行 release 构建，预热 1 组后取 9 组中位数。堆增量含 PID 数组和延迟样本，每组退出时 VM 记账均归零。

| 创建时 | 突发后 | 清空并排空后 | 增量回收率 | 再唤醒 p99 |
|---:|---:|---:|---:|---:|
| 715 B/Actor | 2,667 B/Actor | 779 B/Actor | 96.7% | 43.0 µs |

```bash
target/release/wings build examples/heap-actor-probe.wings -o target/heap-actor-probe
target/release/examples/scheduler_heap_memory --trusted target/heap-actor-probe 4096 8
```

## 跨 Actor 传递与本地 map

`scheduler_transfer` 预热 1 轮后测 32 轮。每轮向 1,000 个接收方扇出并等待全部回执；本地 `map` 每轮对 128 个键执行 1,000 次更新。

| 负载 | 墙钟 µs/次 | 分配次数/次 | 分配 B/次 | 复制 B/次 |
|---|---:|---:|---:|---:|
| 标量对照 | 0.802 | 1.12 | 674 | 0 |
| `bytes`，64 KiB | 1.224 | 2.28 | 781 | 0 |
| `str`，64 KiB | 1.216 | 2.28 | 780 | 0 |
| `json`，10 B | 1.317 | 5.30 | 1,208 | 20 |
| `[int]`，遍历 32 项 | 1.384 | 2.09 | 681 | 0 |
| 本地 `map` 更新 | 0.361 | 2.25 | 906 | 0 |

墙钟耗时为 `elapsed_ns / operations`，含回执和宿主轮询。另用 `transfer-probe` 统计 Rust 分配和载荷复制，不含预热和网络编码。

```bash
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe
cargo run --release --locked -p wings-vm --example scheduler_transfer -- --trusted target/transfer-probe 32
cargo run --release --locked -p wings-vm --features transfer-probe \
  --example scheduler_transfer -- --trusted target/transfer-probe 32
```

## 指标与在途请求

- **抓取开销与在途 `.ask` 探针（本机 Apple M3 Pro，release，单次有界运行）**：
  - `scheduler_metrics`（1,000 至 1,000,000 个空闲 Actor，外加一条闭环请求流，各 3 s 有/无 1 kHz `metrics()` 抓取）：抓取 p50 约 `1.5 µs`，两个窗口的请求服务 p99 均约 `23 µs`。每秒一次的精确邮箱扫描在 1,000,000 个 Actor 时最长约 `94 ms`，只占用抓取线程。
  - `scheduler_asks`（`examples/ask-load.wings`，10 个 owner 及其子 Actor 共发起 2,000 次 ask）：立即回复约 `606k asks/s`，延迟回复采样峰值达到 `1,819` 个在途 ask，`5 ms` 超时全部返回 `Timeout`（排空约 `8.7 s`，因为子 Actor 仍要执行已入队的工作）。这组测量没有记录单个 ask 的延迟或超时滞后。
  - 另一次 `scheduler_asks` 测量使用 `16,384` 槽请求表，每个场景均完成 16,000 次 ask。延迟回复场景同时在途的采样峰值为 `5,809` 个。此前单账户 `2,047` 的上限已取消（见[配置与限制](../applications/limits.md)）。
