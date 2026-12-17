---
order: 6
---

# 指标与故障诊断

```sh
curl -s http://127.0.0.1:8080/metrics/prometheus
curl -s http://127.0.0.1:8080/faults
```

## 指标

`rejected_messages` 统计调度器因排空、请求表已满或资源准入失败而拒绝的外部投递。参数错误和未命中路由不计入。HTTP 503 还可能表示 Actor 暂不可用，排查过载时应同时核对两项计数。

`reactor_wake_writes`（`wings_vm_reactor_wake_writes_total`）统计成功写入网络 Reactor 唤醒管道的次数，包含连接移交。每个分片在休眠前检查新通知，活跃期间到达的多条回复可以在同一轮轮询中处理，无需写管道，因此该指标不代表请求数。

`SchedulerHandle::metrics()` 返回只读 `SchedulerMetrics` 快照（worker 数、draining/closed 状态、存活/活跃 Actor、排队/完成/失败/拒绝消息数、故障数、在途 `.ask` 请求数及其回复/超时/取消/失败累计数、待触发定时器数、五个延迟直方图、`WingsAllocator` 分配与碎片统计及进程 RSS），支持 `wings_vm::prometheus(&snapshot)` 导出（`queued_messages` 以 O(1) 读取按线程分片的计数器，每个邮箱在推入、弹出、放回与退役时更新它；它是逐分片读取的采样和，而 `drain()` 仍以对邮箱的精确扫描确认排空）；延迟直方图使用固定的 2 的幂纳秒桶（首个桶涵盖 256 ns 以内，因此分位数是上界，可能高估至多 2 倍），以 Prometheus 直方图形式导出：`wings_vm_ask_lifecycle_seconds`（`.ask` 调用到完成回复入队）、`wings_vm_ask_timeout_lag_seconds`（请求超时时已超过截止时间多久）、`wings_vm_execution_slice_seconds`（worker 运行一个 handler 或抢占切片，64 取 1 采样）、`wings_vm_schedule_delay_seconds`（Actor 变为可运行到被 worker 认领，按每 16 个队列位置采样一次；它就是唤醒该 Actor 的那条消息在邮箱里等了多久，也是唯一记录的排队等待，因为给每条消息或一部分槽位打时间戳会让封闭回路探针的消息吞吐下降 5% 到 9%）、`wings_vm_gc_pause_seconds`（进程级，与分配器计数一致）。

每个直方图还以 `<name>_max` 给出精确最大值。`SchedulerMetrics.handlers` 与 `wings_vm_handler_execution_seconds{actor,handler}` 给出各 Actor handler 的采样执行时间（计数、总和与最大值，约每 64 次调用采样一次，均值为 `sum / count`）；可选锁竞争观测支持 2 的幂次采样步长（`SchedulerConfig::lock_statistics_sample_stride`）在非采样路径跳过 `Instant::now()` 开销；Actor 异常退出同时写入有界 64 条环形缓冲 `FaultReport`（`recent_faults()` / `drain_faults()`）。

`wings-vm serve --http` 暴露 `GET /healthz`（排水时返回 `503`）、[`GET /readyz`](serve.md)、`GET /metrics`、`GET /metrics/prometheus` 与 `GET /faults`。按请求 ID 查询 Rooms 或 Agent 的单次调用，请使用[网关访问日志](gateway.md)。

## 优雅排水

停止接收新的宿主消息，并在指定时限内等待活跃 handler、排队消息、定时器、在途 Actor 请求和待投递的监控通知。仍在监听存活 Actor 的监控不会阻碍停机。嵌入方应先让与 `begin_drain` 并发的提交返回，再调用 `drain`。超时只报告剩余工作，不会取消它们。收到 `SIGTERM` 或 `SIGINT` 后，TCP/HTTP `serve` 先排空连接，再给调度器最多 250 ms；未排空时会记日志，再关闭调度器。
