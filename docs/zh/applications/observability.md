---
order: 6
---

# 指标与故障诊断

```sh
curl -fsS http://127.0.0.1:9090/metrics
curl -fsS http://127.0.0.1:9090/faults
```

## 指标与管理面

`wings-runtime serve --http` 仅对外提供业务 RPC、存活探针 `GET /healthz`（排水时返回 `503`）与[`GET /readyz`](serve.md)。详细诊断接口（`GET /metrics`、`GET /faults`、`GET /info`）已隔离至独立的 `--admin-http <ip:port>` 管理监听器，业务 HTTP 监听默认不再暴露。非回环地址上的 `--admin-http` 必须通过 `--admin-token <token>` 或环境变量 `WINGS_ADMIN_TOKEN` 启用 Bearer 令牌认证（回环地址同样支持配置令牌）；缺少或错误的令牌返回 `401 Unauthorized`。

`GET /metrics` 以 JSON 返回与 `SchedulerHandle::metrics()` 相同的只读快照，包括 worker 数、排水和关闭状态、Actor 与消息计数、外部入口回复槽占用数（`ingress_replies_active`，与语言内 `.ask` 的 `requests_active`/`requests_ready` 分开统计）、`outbound_tcp_denied` 出站策略拒绝计数、故障数、待触发定时器、`.ask` 结果、延迟采样、`WingsAllocator` 的请求字节数、可用字节数与碎片字节数，以及可获取时的进程 RSS。

`queued_messages` 以 O(1) 读取按线程分片的计数器之和。邮箱在推入、弹出、放回和退役时更新计数。快照逐个读取分片，`drain()` 则直接核对邮箱、活跃 Actor、定时器、在途请求、在途宿主 I/O（`remaining_host_io`）、延迟回复（`remaining_deferred_replies`）与监控通知以确认排空。

`rejected_messages` 统计调度器因排空、请求表已满或资源准入失败而拒绝的外部投递。同快照下的 `rejections` 对象进一步按原因拆分：`draining`、`request_table_full`、账户层级（`runtime_quota`、`tenant_quota`、`process_quota`）以及耗尽维度（`quota_bytes`、`quota_processes`、`quota_messages`、`quota_requests`）。资源耗尽错误同时携带账户层级、耗尽维度、请求量、上限与当前用量。参数错误和未命中路由不计入。HTTP 503 还可能表示 Actor 暂不可用，排查过载时应同时核对两项计数。

`reactor_wake_writes` 统计成功写入网络 Reactor 唤醒管道的次数，包含连接移交。每个分片在休眠前检查新通知，活跃期间到达的多条回复可以在同一轮轮询中处理，无需写管道，因此该指标不代表请求数。

## 延迟与故障

首次排障可直接通过主工具链对 `--admin-http` 管理面执行只读检查：

```sh
wings-runtime inspect 127.0.0.1:9090 --token "$WINGS_ADMIN_TOKEN"
```

`wings-runtime inspect` 请求 `/info`（响应上限 4 MiB；加 `--json` 输出原始 JSON），与管理端共用 `RuntimeInfoSnapshot` 结构（`schema_version: 1`），对必需字段、版本号及直方图桶计数执行严格校验，不将缺失或类型错误字段静默渲染为 `0`；缺失的可选指标（如不可用的 RSS 或零采样延迟的 p99/max）明确显示为 `n/a`，并将外部入口回复槽（`ingress`）与语言内 `.ask` 请求槽（`ask`）分开展示。如需多次采样差分分析，也可使用 `wings-examples` 中的 `python3 scripts/diagnose.py http://127.0.0.1:9090 --seconds 5`。远程访问时请在 `--admin-http` 前部署 TLS 反向代理并开启 Bearer 令牌校验。这些工具不导出消息正文或故障载荷。

结合路由 503 阶段（`entry` 或 `target`）核对调度延迟和队列深度。用处理器采样定位耗时操作，查看 `gc_pause` 的回收耗时、`fault_reports_recorded` 的故障增量，用监督日志确认是否频繁重启。若 `host_io_inflight` 持续偏高而执行耗时低，核对上游时间和截止时间。这个指标统计已受理的异步任务，包含排队任务，不含空闲连接。两次采样不能锁定具体 PID，也不能直接断言上游变慢。

`latencies` 下的每个直方图包含 `count`、`sum_ns`、精确最大值 `max_ns` 和 28 个**非累计**桶的计数。首桶上界是 256 ns，此后每桶上界翻倍，最后一个桶无上界。根据有限桶上界估算的分位数不等于实际耗时。

| 字段 | 计时区间 | 采样 |
| --- | --- | --- |
| `ask_lifecycle` | 从调用 `.ask` 到完成通知进入调用方队列 | 全部 |
| `ask_timeout_lag` | 从截止时间到实际判定超时 | 全部超时请求 |
| `execution_slice` | worker 执行 handler 或抢占切片 | 每 64 次取 1 次 |
| `schedule_delay` | 从 Actor 变为可运行到 worker 认领 | 每 16 个队列位置取 1 个 |
| `gc_pause` | 进程级垃圾回收 | 全部 |

`schedule_delay` 只记录唤醒 Actor 的那条消息的排队时间。封闭回路探针中，给每条消息或部分采样槽位加时间戳会让吞吐下降 5% 到 9%。`handlers` 按 Actor 和 handler 给出 `samples`、`sum_ns` 和 `max_ns`。每个 worker 维护只追加的原子行，快照读取不需要获取记录锁。当 `samples` 非零时，采样均值为 `sum_ns / samples`。可用 `SchedulerConfig::lock_statistics_sample_stride` 按 2 的幂次采样锁竞争，未采样时跳过时钟读取。

Actor 故障写入最多保留 64 条 `FaultReport` 的环形缓冲区（`recent_faults()` / `drain_faults()`）。从源码编译时，每条报告包含 `source_line`（模块清单中记录的失败 handler 声明行号，从 1 开始）与 `call_stack`（故障时活跃的受管调用帧，从最内层到最外层，各含函数名与声明行号）。运行时以环形缓冲区保留最近 32 帧，因此深层递归保留最内层帧；被内联的叶函数调用归属到外层帧。按请求 ID 查询 Rooms 或 Agent 的单次调用，请使用[网关访问日志](gateway.md)。可重定位目标文件还包含 DWARF 行表，按指令记录源文件与从 1 开始的行号，供外部调试器与性能分析工具使用。

启动 `wings-runtime` 前设置 `WINGS_PROFILER=1`（或在嵌入时调用 `set_profiler_enabled(true)`），可为 `WorkerClaim`、`ActorGc`、`SafepointPreempt` 与 `ReactorPoll` 输出内核级时间线区间标记（macOS 走 `kdebug_signpost`，Linux 走 `ftrace` `trace_marker`）。默认关闭时仅执行一次 relaxed 原子读取。

## Prometheus

运行时只提供 JSON 快照。如需文本格式，在 [wings-metrics 导出工具](https://github.com/wings-lang/wings-metrics/tree/5fe54d72989bf16379d68cd7b381c7608c474666#prometheus-exporter)所在仓库的根目录用 Python 3.9 或更高版本运行：

```sh
python3 tools/prometheus.py --vm-port 9090 --listen 9108
```

将本机抓取目标设为 `http://127.0.0.1:9108/metrics`。导出工具每次抓取都读取回环上的 `--admin-http` 管理端口（`127.0.0.1:9090/metrics`），将纳秒换算为秒，并累加直方图各桶的计数。快照格式错误、超过 4 MiB 或上游请求失败时返回 `502`。运行时和 Wings 应用本身不依赖 Python。

## 优雅排水

停止接收新的宿主消息，并在指定时限内等待活跃 handler、排队消息、定时器、在途 Actor 请求和待投递的监控通知。仍在监听存活 Actor 的监控不会阻碍停机。嵌入方应先让与 `begin_drain` 并发的提交返回，再调用 `drain`。超时只报告剩余工作，不会取消它们。收到 `SIGTERM` 或 `SIGINT` 后，TCP/HTTP `serve` 先排空连接，再给调度器最多 250 ms；未排空时会记日志，再关闭调度器。
