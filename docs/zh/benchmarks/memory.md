---
order: 4
---

# 内存与 Actor 密度

本机 `scheduler_sparse` 在百万空闲标量 Actor 下测得每个约 560 B 堆。该规模未与 BEAM 配对，也不等于百万在线连接。

## 激活后再回到空闲

使用计数器产物运行 `scheduler_sparse --trusted ARTIFACT 100000 --activate-all 10`。`--activate-all` 可指定 1 至 100 轮，默认 1 轮。探针在记录堆基线前分配 PID 数组，创建后先采样，再让少量 Actor 处理消息，随后每轮以每批 32 个的方式向所有 Actor 发送 `get`，排空后再次采样。JSON 字段 `activation_rounds` 记录轮数。

本机 Apple Silicon、release、两个 worker 使用相同产物完成了一次前后对比。压缩邮箱控制块并回收较早空闲的邮箱分块后，冷启动每个 Actor 从 579 B 降至 515 B，十轮全量激活再空闲后从 1,220 B 降至 518 B。两次运行退出后均完整退账。这里统计 `WingsAllocator` 可用堆增量，不是 RSS、配额预留或 BEAM 配对结果。

## 指标与在途请求

- **抓取开销与在途 `.ask` 探针（本机 Apple M3 Pro，release，单次有界运行）**：
  - `scheduler_metrics`（1,000 至 1,000,000 个空闲 Actor，外加一条闭环请求流，各 3 s 有/无 1 kHz `metrics()` 抓取）：抓取 p50 约 `1.5 µs`，两个窗口的请求服务 p99 均约 `23 µs`。每秒一次的精确邮箱扫描在 1,000,000 个 Actor 时最长约 `94 ms`，只占用抓取线程。
  - `scheduler_asks`（`examples/ask-load.wings`，10 个 owner 及其子 Actor 共 2,000 个在途 ask）：立即回复约 `606k asks/s`，延迟回复采样峰值达到 `1,819` 个在途 ask，`5 ms` 超时全部返回 `Timeout`（排空约 `8.7 s`，因为子 Actor 仍要执行已入队的工作）。这些运行不测量单个 ask 的延迟或超时滞后，目前也没有对应的阶段时间戳。
  - `scheduler_asks` 现在驱动至多 16,000 个在途 ask（请求表容量 `16,384`）：每个场景下 16,000 个全部完成，延迟回复场景峰值同时在途 `5,809` 个。此前单账户 `2,047` 的上限已取消（见[配置与限制](../applications/limits.md)）。

## 有堆 Actor 与大载荷传递

- `scheduler_heap_memory`（`examples/heap-actor-probe.wings` 对照 `examples/counter.wings`）在创建、突发激活（含 `str`、`[int]`、`map<int, str>` 状态）、清空排空、再次激活与退出阶段分别记录 `WingsAllocator` 堆增量、OS RSS/footprint、VM 配额余额与唤醒延迟。在一次本机 Apple Silicon release 测量中（1,000 个 Actor、8 轮突发），有堆 Actor 从创建时的 `1,136 B/Actor` 增至突发后的 `4,359 B/Actor`，清空状态并触发空闲堆休眠收缩后回落至 `1,514 B/Actor`（回收约 83% 突发增量），退出后 VM 配额完全退账为 `0`。
- `scheduler_payload_transfer`（`examples/string-values.wings`）分别测量 `>= 256 B` 大载荷重复投递/回显延迟、分配器增量与 JSON 编码开销，避免将内部引用共享等同于网络输出开销。
