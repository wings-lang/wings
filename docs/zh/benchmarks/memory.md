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
  - `scheduler_asks`（`examples/ask-load.wings`，10 个 owner 及其子 Actor 共发起 2,000 次 ask）：立即回复约 `606k asks/s`，延迟回复采样峰值达到 `1,819` 个在途 ask，`5 ms` 超时全部返回 `Timeout`（排空约 `8.7 s`，因为子 Actor 仍要执行已入队的工作）。这组测量没有记录单个 ask 的延迟或超时滞后。
  - 另一次 `scheduler_asks` 测量使用 `16,384` 槽请求表，每个场景均完成 16,000 次 ask。延迟回复场景同时在途的采样峰值为 `5,809` 个。此前单账户 `2,047` 的上限已取消（见[配置与限制](../applications/limits.md)）。

## 有堆 Actor 与大载荷传递

- `scheduler_heap_memory`（`examples/heap-actor-probe.wings` 对照 `examples/counter.wings`）在创建、突发激活（含 `str`、`[int]`、`map<int, str>` 状态）、清空排空、再次激活与退出阶段分别记录 `WingsAllocator` 堆增量、OS RSS/footprint、VM 配额余额与唤醒延迟。在本机 Apple Silicon release 下连续五次运行（1,000 个 Actor、8 轮突发），堆用量从创建时的 `1,136 B/Actor` 增至突发后的 `3,076 B/Actor`。清空状态、收紧空闲堆/邮箱收缩并在 worker 空闲时刷出分配器线程本地计数后，堆用量回落至 `1,204 B/Actor`，回收了 `96.5%` 的突发增量（`(3,076 - 1,204) / (3,076 - 1,136)`），首次唤醒 p50 `7.1–8.5 µs`、p99 `18.8–42.4 µs`。退出后 VM 字节用量归零。
- `scheduler_payload_transfer`（`examples/string-values.wings`）分别测量 `>= 256 B` 大载荷重复投递/回显延迟、分配器增量与 JSON 编码开销，避免将内部引用共享等同于网络输出开销。

## 跨 Actor 传递

```bash
target/release/wings build examples/transfer-probe.wings -o target/transfer-probe
cargo run --release --locked -p wings-vm --features transfer-probe \
  --example scheduler_transfer -- --trusted target/transfer-probe 8
```

预热一轮后，每轮等待 A → B → C 的 C 或扇出到的全部 100、1,000 个接收方回执。每种拓扑宽度都会先跑标量对照 `scalar_control`，用 `payload_cpu_ns_per_op`、`payload_allocations_per_op` 和 `payload_allocated_bytes_per_op` 将载荷转发成本与确认回执及宿主轮询（`host_polls`）分离。各轮复用输入：256 B、4 KiB、64 KiB 的 `bytes` 和 ASCII `str`，32 个元素的 `[int]`，以及 10 字节 `json` 文档。`map` 单独在 Actor 内测量，每轮对 128 个键执行 1,000 次更新。一次操作指载荷传递一跳或一次 map 更新，不含回执条数。

可选计数器统计成功的 Rust 分配和重新分配。复制字节只统计缓冲区转为共享存储、内联导出与导入（含标量列表元素），不含分配器搬移或协议编码。GC p99 是直方图桶上界，无有限样本时为 `null`。`heap_drop_bytes`、`heap_drop_ratio` 与 `vm_drop_bytes` 分别对比清空前后的分配器堆和 VM 配额；`wake_ns` 测暂停 20 ms 后首次查询入口 Actor 的耗时。将带载荷消息接入可复用 worker 协程（配合紧凑 `EnvelopePayload` 枚举与标量列表单次预留导出）后，本机 Apple Silicon 下 1,000 目标扇出 `bytes`/`str` 耗时降至约 `2.7–2.9 µs/op`（扣除标量对照约 `0.8–1.0 µs/op`，复制字节 `0 B`，GC p99 `4,096 ns`），`[int]` 约 `4.4 µs/op`，`json` 约 `2.7 µs/op`。探针检查退出时 VM 用量归零。不要用开启计数的构建做吞吐验收。
