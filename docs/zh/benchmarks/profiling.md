---
order: 5
---

# 性能分析工具

## Wings 读写微基准

共享 Apple M3 Pro，两个常驻的运行时进程（release 构建）通过标准输入输出接收相同请求。基线为未启用这组优化的 Wings，优化版使用 Map 读取与遍历优化、JSON 访问索引和连续拼接或追加融合。耗时包含标准输入输出和消息调度，单位为每请求微秒。

| 操作 | 基线 (µs) | 优化版 (µs) | 加速比 |
|---|---:|---:|---:|
| Map 整数键命中（带默认值） | 15.782 | 10.216 | 1.54× |
| Map 全量遍历 | 10.028 | 9.406 | 1.07× |
| JSON 重复读取末字段 | 362.449 | 79.275 | 4.45× |
| JSON 数组顺序读取 | 78.461 | 29.615 | 2.65× |
| 拼接 8 段 256 B 字节串 | 48.167 | 19.661 | 2.48× |
| JSON 数组追加 8 个整数 | 110.850 | 40.371 | 2.56× |

前四项使用 128 个元素，每次请求读取 128 次或完整遍历一次。后两项每次请求重复 32 组。每个运行时进程针对每项测试预热 24 次，再交替先后顺序测 11 对，每轮 128 个请求，逐条校验回复。各列分别取中位数，加速比按每对的基线耗时除以优化版耗时计算。

## 吞吐测试模式

用同一计数器产物运行 `scheduler_throughput [--observe-locks] --trusted ARTIFACT WORKERS ACTORS PER_ACTOR REPS PRODUCERS [MODE]`。比较不同 worker 数量时固定生产线程数 `PRODUCERS`，并保持 `ACTORS × PER_ACTOR` 小于 `2^22`。传入 `--observe-locks` 会附加各 worker 的互斥锁各阶段等待/持有统计、worker 线程 CPU 以及 `FastSlot`/邮箱自旋竞争统计。单向 `set` 的吞吐计时持续到最后一批 `get` 回复到达，探针还会核对消息完成数与资源退账。

- `burst`（默认）逐个向分配的 Actor 集中投递；`round-robin` 在每个生产线程分配到的 Actor 之间轮转投递。
- `shared` 将每个 Actor 的消息分给多个生产线程。设 `ACTORS=1` 可单独观察同一邮箱的争用。
- `batched` 按相同比例分配消息，每次最多发送 8 行，只重试未接收的后缀。请在单 Actor 下与 `shared` 对比；多个 Actor 时遍历顺序不同。
- `mixed` 在轮转投递期间向独立 Actor 同步请求 `get`，两次请求的发起时间至少相隔 50 µs。`heartbeat_p99_ns` 合并各轮样本计算，排空阶段不再发起请求，无样本时为 `null`。它用于观察争用，不能替代配对公平性基准。

`send_per_second_median` 计时到生产线程结束，`messages_per_second_median` 则包含排空队列和等待最后一批回复的时间。两者的差距反映发送结束后剩余的工作量。`migrations_median` 统计所有计数器 Actor 更换 worker 的总次数，包含最后一批读取，不包含心跳 Actor。各字段分别取多次运行的中位数。

## 混合负载下的 worker 数量

共享 Apple M3 Pro（6 个性能核与 6 个能效核），release，4 个生产线程，256 个 Actor，每个接收 2,000 条 `set`。每组 15 轮，取 5 组中位数，关闭锁观测。完成吞吐包含排空，心跳只在发送期间采样。

| worker 数 | 发送（百万条/秒） | 完成（百万条/秒） | 心跳 p99 (µs) | 迁移次数 |
|---:|---:|---:|---:|---:|
| 1 | 94.82 | 15.99 | 4.3 | 0 |
| 2 | 58.99 | 25.72 | 3.1 | 610 |
| 4 | 42.34 | 35.24 | 3.4 | 3,946 |
| 8 | 35.39 | 32.19 | 3.1 | 270 |

完成吞吐在 4 个 worker 达峰。另开 `--observe-locks` 测 5 组单轮，4 和 8 个 worker 的邮箱争用中位数分别为 0 和 17 次，累计等待 0 和 0.086 ms，worker CPU 合计 63.5 和 86.0 ms。4 个生产线程共用一个邮箱、4 个 worker 时，争用达 9,204 次，累计等待 101.7 ms，关闭观测时完成吞吐 1,538 万条/秒。各线程等待可重叠。

### 多 worker 扩展性诊断

现有数据未显示调度器互斥锁或邮箱锁是瓶颈（`--observe-locks` 下全局 `claim` 仅 `1–8` 次、`FastSlot` 争用为 `0`、邮箱争用仅 `0.001%`）。进一步交叉对比显示：`round-robin` 下只要供给匹配消费（`producers == workers` 达 `35.6M/s`，或固定 `producers=8` 达 `38.8M/s`）以及邮箱保持非空的 `burst` 模式（`p=4` 下 `w=4 → w=8` 由 `25.2M` 升至 `29.3M/s`），吞吐均单调扩展至 8 worker；而在不超核的 `p=2` 下，`w=2 → w=4` 吞吐即由 `25.2M` 跌至 `8.0M/s`。回落主因是 `round-robin` 模式下 `workers > producers` 时消费快于供给，使 256 个邮箱频繁发生 `0 <-> 1` 空邮箱翻转，叠加 `index >= 4` 溢出 worker 零自旋立即 `park`，把生产线程拖入高频 `push_and_wake` 与 `unpark` 系统调用。本机交替 A/B 测试中，把 home 分散到全部 8 个 worker、降低窃取阈值或让溢出 worker 自旋仍会降低本机吞吐。

**TODO：在独占核心上复测。** 固定 `4` 与 `8` 个生产线程（`round-robin`、`burst`、`batched` 及 `scheduler_asks`），使用 `taskset` 隔离核心并扫测 `1 / 2 / 4 / 8 / 16` 个 worker，另开 `--observe-locks` 轮次核对 worker CPU 与唤醒开销，再决定是否调整默认调度策略。

```bash
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --trusted target/counter 4 256 2000 15 4 mixed
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --trusted target/counter 8 256 2000 15 4 mixed
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --trusted target/counter 4 1 512000 15 4 shared
cargo run --release --locked -p wings-runtime --example scheduler_throughput -- --observe-locks --trusted target/counter 4 1 512000 1 4 shared
```

## HTTP 长连接容量

先运行 `wings build-exe examples/counter.wings --listen http -o target/counter-http` 构建独立 Counter。在启用 cgroup v2 的专用 Linux 环境中从少量连接开始，确认内存和描述符余量后再增加 `--connections`。例如：

```sh
sudo systemd-run --quiet --wait --pipe --collect -p "User=$(id -un)" \
  -p PrivateNetwork=yes -p MemoryMax=12G -p LimitNOFILE=1048576 \
  -p LimitCORE=0 -p LimitCPU=360 -p RuntimeMaxSec=600 \
  python3 "$PWD/scripts/measure_keepalive.py" "$PWD/target/counter-http" \
  --connections 10000 --idle 32 --workers 1
```

探针绑定多个回环源地址，逐条校验 HTTP 请求，确认超出连接上限时返回 HTTP 503，空闲后再复用原套接字。释放一个槽位后检查能否重新接入，最后等待服务端描述符数量恢复。`server_rss_kib` 仅统计服务进程，整个 cgroup 还包括客户端与内核计费。`serial_get` 在最多 64 条连接上串行采样 4,096 次往返，不代表并发吞吐。探针最多允许 1,000,000 条连接。两个进程各自至少需要 `连接数 + 128` 个描述符，系统还需同时容纳所有连接的两端。确保建连和复用轮次不会超过[空闲超时](../applications/limits.md)。

要在这些原连接上测并发吞吐，先运行 `cc -std=c11 -O3 scripts/keepalive_load.c -o target/keepalive-load`，再给探针命令追加 `--load-client "$PWD/target/keepalive-load"`。`serial_get` 结束后，客户端先用 64 条固定连接做 64 路闭环请求，连接数够时再让这 64 路在最早建立的 4,096 条连接间轮转。连接数达到 8,192 时，还会用最后建立的 4,096 条连接重复轮转。每路收到并校验完整响应后才发送下一次 `POST /get`。每组预热 1 秒、采样 5 秒。

`concurrent_get` 报告连接池起始下标 `first`（从 0 开始）、计入最后一批响应等待时间的 QPS、每个已完成请求在两端进程分别消耗的 CPU 微秒数，以及以微秒计的往返延迟 p99 和 p99.9（最后一档为 1 秒及以上）。对比两组轮转结果，观察建连先后是否影响测量。对照测试应保持 `tcp_ehash_entries` 一致：Linux 上的负值表示使用共享 TCP 套接字哈希表。探针仅在该设置可读时记录，不会修改它。

`--connections` 指保持打开的连接数，不是并发请求数。每轮采样期间其余连接保持空闲。需为采样预留时间，为额外的客户端进程预留内存。采样结束后，探针仍会在每条原连接上校验 Counter 状态。

## 优化实验纪律

任何面向吞吐或内存的激进优化（如超块检查合并、协程帧复用、无锁邮箱批处理、对象池化、紧凑布局或未来的分代/移动式 GC）必须遵循：

1. **不牺牲安全边界换取跑分**：不得移除强制 safepoint、栈界检查或三级资源准入来刷高吞吐数字。
2. **先归因再改动**：可选 `--observe-locks` 会报告调度器互斥锁各阶段的等待/持有时间、worker 线程 CPU，以及 FastSlot/邮箱自旋竞争（竞争获取次数、失败尝试、让出次数和等待时间），并支持通过 `SchedulerConfig::lock_statistics_sample_stride` 配置 2 的幂次采样步长以控制计时开销；观测时仍保留直接执行与批处理快路径。观测结果仅用于归因，不作为性能验收结论。
3. **配对 A/B 验收与果断回退**：单项优化在同业务五对交替长测下对比吞吐、p99/p999、拒绝数与分口径内存（Linux RSS/PSS、macOS RSS/physical footprint）；无稳定收益或引发尾延迟退化时直接回退，不保留无效复杂度。

## 尾延迟归因观测模式

开环报告会保留最慢的 50 个请求及其 sequence、Actor、admission/observed 偏移、在途深度和前一请求到达间隔，并保留有界普通请求样本。trace 缓冲刷盘区间会与这些请求的存活区间关联；overlap 只表示请求尚未结束时发生了同步刷盘，不证明刷盘导致了该次延迟。`flushes_truncated` 与逐请求 `trace_flush_overlap_count` 会明确保留这一限制。

以下附加观测器均为显式开启，便于做开销 A/B，而不是静默混入正式验收：

- `--disable-memory-sampler` 跳过内存探针构建、preflight 与周期采样。运行会报告零样本和 `all_samples_complete: null`，内存中位数为 `null`，`memory_acceptance_enabled` 与 `memory_gate_applicable` 均为 `false`，`memory_gate_passed` 为 `false`，组合双门禁不能通过。该模式只用于观测器开销 A/B，不能用于内存验收；启用采样时，零样本或样本不完整同样不能通过内存门禁。`--disable-fine-throttle-sampler` 只关闭约 10 ms 的 `cpu.stat` 读取器；配置配额后，每秒一次的粗粒度 cgroup 读数仍会保留。
- `--thread-schedstat` 在 Linux 上最多采样 64 个子进程 TID，并把有界完整区间与逐 TID 行写入 `*.schedstat.json`，同时记录 SHA-256。请求关联只使用与请求存活区间重叠的完整采样区间。全局区间结束时间在 procfs 读取之后获取，而每个 TID 的增量各自覆盖该线程上次读取到本次读取的区间，因此仍存在边界偏移。它不提供精确的 wakeup-to-claim 延迟，也不能证明某个 TID 执行了该请求；BEAM 因尚未建立共同时钟映射，只报告 TID 总量。线程截断、采样器错误、join 超时和 task root 消失都会在产物中显式标记。
- `--request-trace-targets a,b,c` 或 `--request-trace-stride N` 会在 setup 完成后开启仅用于 Wings 的定向请求 ring。label 是负载中的正请求 sequence 参数，并在发送前确定选择。最多保留 64 个请求、每请求 24 个阶段事件（admission/selection、mailbox/ready、pop、slice、reply publication 与 driver observation），并记录 slot/generation、记录线程 TID、worker 和 `CLOCK_MONOTONIC` 时间戳。`admission` 指 reply slot 与 envelope 准入之后的发送路径选择点，不是 driver 的最早时间戳。完整事件写入带 SHA-256 的 `*.request-trace.json`，最慢/普通保留请求只附带各自的有界阶段耗时；多 slice 指标明确区分首次 pop/slice 开始与最后一次 slice 结束。`requests_truncated` 与 `events_dropped` 分别暴露选择截断和事件丢弃；`complete` 只检查 admission、mailbox publication、reply publication 与 observation 四个边界，不要求所有可选阶段都存在。这些运行仅用于诊断，不能证明配对性能门禁。

手动 benchmark workflow 提供相同开关并上传 JSON 报告及有界详细产物。schedstat 与请求阶段边界只能缩小待排查区间；它们不会把整个 cgroup 的节流计数或采样区间计数变成“某个 worker/runtime 线程被停住”的因果证据。

配对负载未单独测量大量 Actor `.ask` 同时在途的成本；`scheduler_asks`（至多 16,000 个在途 ask，带生命周期与超时滞后直方图）是目前唯一的探针，且不是配对对照。请求分片已使用 O(1) 计数与截止时间索引，扫描不再是嫌疑点；改动前先做剖析。

## 混合 HTTP+CPU 与逐线程采样

先构建 release 版 `wings` 和 `wings-runtime`。保留单个 `/inc` 计数器。测隔离时用一个计算客户端和一个计算 Actor；测扩展时固定较多的 Actor 和客户端，只改变 worker 数。每个客户端通过 `/workers/<id>/cpu` 访问 `examples/mixed-http.wings` 中的计算 Actor。

```bash
python3 scripts/measure_mixed_http.py --runtimes wings --workers 2 --cpu-iters 500000 --warmup-seconds 2
python3 scripts/measure_mixed_http.py --runtimes wings --sweep-workers 1 2 4 8 \
  --cpu-actors 16 --cpu-clients 16 --cpu-iters 500000 --rate 5000 --warmup-seconds 2
python3 scripts/measure_mixed_http.py --runtimes wings go beam bun node --workers 2 \
  --cpu-iters 500000 --rate 5000 --warmup-seconds 2 --cpu-quota 200%
```

短请求进程与计算客户端先执行独立预热（`--warmup-seconds`），再按同一单调时钟窗口采样。先检查计数器回包、计算结果不符、错误、拒绝、超时、漏发、跨窗口完成数和发压延迟，再解读 p99、p99.9 和扩展比。请求延迟从实际发出时计起。`--cpu-only` 跳过 `/inc`。`--server-cpus` 与 `--client-cpus` 在 Linux 上分别绑定服务端与客户端亲和核，`--cpu-quota` 通过 `systemd-run` 的 `CPUQuota=` 为每个运行时施加相同的硬 cgroup CPU 配额。报告在 `by_class` 中将单实例（`single_instance`：Bun、Node.js）与多 worker（`multi_worker`：Wings、Go、BEAM）分开列出；未启用 `--cpu-quota` 时，`GOMAXPROCS` 与 `+S` 只控制 worker 数量，不保证相等的硬 CPU 配额。`scripts/measure_thread_cpu.py` 在 Linux 按 TID 识别线程；macOS 的 `ps -M` 按行估算，线程顺序改变时可能归错。

本机 Apple Silicon release 探针样本（非硬配额裸金属正式验收）：16 个计算 Actor/客户端（500,000 轮）纯计算扩展比相对 1 worker 在 4 workers 达 `5.68×`、8 workers 达 `7.06×`；2 workers、5,000 req/s 混跑短请求隔离测得 `/inc` p99 `0.285 ms`、p99.9 `0.363 ms`（后台计算完成率 `863.6/s`，零错误/拒绝/不符），同条件 Go（`p=2`）p99 `0.400 ms` / p99.9 `1.158 ms`，BEAM（`+S=2`）p99 `0.308 ms` / p99.9 `0.503 ms`，单实例 Bun / Node.js p99 分别为 `2.574 ms` / `1.427 ms`。

## 流式消息送达

`cargo test -p wings-runtime --lib slow_readers_isolate -- --nocapture` 逐条写到慢端返回背压，再检查正常连接的 128 次收发。一次本机调试构建中，0、1、4、8 个慢端下正常连接 p99 分别为 55.6、55.4、82.7、75.7 µs。单连接观测积压最大 57,864 B，上限 65,536 B。8 个慢端依次恢复读取共耗时 13.8 ms，9 次重连全部成功，关闭后套接字许可和资源额度恢复。该测试只覆盖回环 TCP，不代表 SSE 或 WebSocket 端到端延迟。

```bash
python3 scripts/verify_ws.py
python3 scripts/verify_ws.py --shards 20 --conns-per-shard 500 --inbound-max-sockets 10100
python3 scripts/verify_http_sse.py
python3 scripts/verify_http_sse.py --shards 20 --conns-per-shard 500 \
  --slow-clients 0 --messages 3 --inbound-max-sockets 10100 --reconnect-rounds 2
```

每个分片持有一个回环监听器。客户端每条连接需一个描述符，服务端[入站额度](../applications/limits.md)需覆盖全部监听器和连接。SSE 初始注释与带序号的完整事件分别计时，并拆分报告 RPC 派发（`rpc_dispatch_*`）、首字节（`first_byte_*`）、客户端排空墙钟（`drain_wall_*`）和客户端读 CPU（`client_read_cpu_ms`）。脚本检查遗漏、重复、内容错误和乱序，单列延迟读取的客户端，分批检查断开（`--close-batch`），支持多轮重连校验（`--reconnect-rounds`）与跨分片源端口复用（`--source-port-base`，避免 5 万连接时临时端口耗尽）。RSS 包含服务端分配器和运行时，不能与每条连接 4 KiB 的基础预留等同。延迟读取未必填满内核缓冲区，运行时另有慢端测试强制触发背压并检查自动排空。

`verify_ws.py` 除验证分段、多帧、关闭和重连外，也支持 `--shards` / `--conns-per-shard` 在 `examples/ws-echo-server.wings` 上测量分片稳态连接回显吞吐、回显 p99、慢端排空和重连成功率（仅测固定握手回显示例，不外推到完整 RFC 6455 服务）。将订阅任务处理已有缓冲的逻辑移入同步辅助函数（`run_subscribe_loop` 的 `Future` 由 `4,592 B` 缩至 `536 B`）并将 `ConnEntry` 仅用于 `OP_READ` / `OP_WAIT_CLOSE` 的缓冲读状态抽离为订阅后释放的 `ReadAux` 后，本机 Apple M3 Pro release 下 1k、10k、50k SSE/WS 稳态 `io.tcp.listen` 每连接 `WingsAllocator` 堆可用增量降至 `~1.74–1.84 KiB/conn`（50k SSE `1,801.5 B/conn`、50k WS `1,737.0 B/conn`）、每连接 RSS 增量降至 `~1.76–2.03 KiB/conn`（改前分别为 `~6.60–6.70 KiB/conn` 堆与 `~6.78–7.03 KiB/conn` RSS），零错误且断开后连接与订阅数归零（`after_disconnect_subs == 0` / `after_disconnect_open == 0`）。50k SSE 广播拆解显示，RPC 派发耗时约 `0.2 ms`，服务端 4 worker 完成全部 50,000 次写入约 `142 ms`（`~351k writes/s`，2 worker 约 `300 ms`），本机连续多消息的高尾延迟主要受 macOS `lo0` 回环内核 `Send-Q` 拥堵及客户端 `kevent` 碎片化排空影响。
