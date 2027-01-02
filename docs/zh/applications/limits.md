---
order: 7
---

# 配置与容量限制

以下选项用于 `wings-runtime serve`。Actor 槽位、网络连接和请求表容量分别受限。

| 参数 | 默认值 | 可用范围 |
|---|---|---|
| `--workers` | 2（local HTTP 为 1） | 1–16 |
| `--reactors` | workers | entry-instances 到 workers；local HTTP 须等于 workers |
| `--max-connections` | 65,536 | 1–1,048,576，所有 HTTP 或 TCP 分片合计 |
| `--inbound-max-sockets` | 1,024 | 1–65,536，按调度器限制 `io.tcp.listen` |
| `--idle-timeout-secs` | 300 | 1–86,400 秒，仅 HTTP 或 TCP |
| `--drain-timeout-secs` | 5 | 1–300 秒，收到首个 `SIGINT`/`SIGTERM` 后的优雅排水超时，仅 HTTP 或 TCP |
| `--http-max-body-bytes` | 65,536（64 KiB） | 65,536–4,194,304（4 MiB），仅 HTTP |
| `--http-max-response-bytes` | 131,072（128 KiB） | 131,072–4,194,304（4 MiB），仅 HTTP |
| `--actors` | 256 | 1–2,097,152 |
| `--messages` | 256 | 1–16,384 |
| `--requests` | 1,024 | 1–16,384 |
| `--entry-instances` | 1 | 1–min(reactors, actors) |
| `--heap-records` | 256 | 1–65,536 |
| `--spawn-heap Actor=数量` | 未设置 | 按 Actor 类型指定 1–65,536 个记录槽 |
| `--message-nodes` | 1,024 | 1–262,144，跨 Actor 消息、回复与 `spawn` 的类型化节点预算 |
| `--message-bytes` | 65,536（64 KiB） | 1–4,194,304（4 MiB），跨 Actor 消息、回复与 `spawn` 的载荷字节预算 |

`--spawn-heap LiveView=1024` 只调整通过 `spawn` 创建的 `LiveView` 的堆容量。使用应用包中 `process` 的名字，不是路由别名。可以为不同类型重复指定，不接受重复类型或未知名称。入口实例仍由 `--heap-records` 控制。普通用堆子 Actor 默认继承父级容量且不超过 64，父级无堆时使用 64。显式容量不改变消息、请求和字节配额。

## 单值、消息与宿主 I/O 上限

Wings 将单 Actor 本地值上限、跨 Actor 消息预算、宿主 I/O 帧上限与三级内存准入（`Process -> Tenant -> Runtime`）分开限制：

| 层级 | 上限 | 说明 |
|---|---|---|
| 本地单值 | `bytes` / `str` / `json`：`4 MiB`（`json` 深度 `32`）；`map<K, V>`：`65,536` 项 / `8 MiB`；堆槽：`1–65,536` | 约束单 Actor 内部构造的值（`local_construct` 阶段） |
| 跨 Actor 消息 | 默认 `1,024` 个类型化节点 / `64 KiB` / 深度 `16`；最高可调至 `262,144` 节点 / `4 MiB` | 作用于 `tell`、`ask`、回复和参数化 `spawn`（`send` / `receive` 阶段） |
| 宿主 I/O 与入口 | `hostcall` 载荷：`64 KiB`；JSON-RPC 单行：`64 KiB`；HTTP 请求体：默认 `64 KiB`（最高 `4 MiB`）；HTTP 响应：默认 `128 KiB`（最高 `4 MiB`） | 与 `--message-nodes`、`--message-bytes` 独立（`host_io` 阶段） |
| 三级资源账户 | `Process -> Tenant -> Runtime` 的字节、消息、请求、进程配额 | 所有可增长分配与传输缓冲均在分配前准入 |

顶层 `map<K, V>` 占用 `1 + 2 × 项数` 个类型化节点（1 个 Map 根节点加上每项的键节点与值节点）。默认 `1,024` 节点预算下，`map<int, int>` 最多传递 `511` 项（`1,023` 个节点）；传递 `512` 项需要 `1,025` 个节点，会明确报出处于 `send` 阶段、受限于 `message_nodes`、请求量 `1025`、上限 `1024`。配置 `--message-nodes 1025` 后接收方可完整读到全部 `512` 项，同时 `hostcall` 载荷上限仍保持 `64 KiB` 不变。

单值上限不等于 Actor 可用内存。例如，构造或发送一个 `4 MiB` 字节缓冲区虽未超过 `4 MiB` 的本地 `value_bytes` 单值上限，但 Actor 仍需在 `4 MiB` 之外为堆槽表、协程栈、邮箱信封以及临时复制/序列化缓冲留出空间。若将进程字节配额恰好设为 `4 MiB`，构造 `4 MiB` 缓冲区会在 `process_bytes` 准入处失败，而不是报 `value_bytes` 超限；堆槽用满则会单独报出 `heap_slots`，与三级字节准入失败清晰区分。

## 网络限制

`--inbound-max-sockets`（`SchedulerConfig::inbound_max_sockets`）合计监听器和已接入连接。它不授予[入站 TCP](hostcall.md) 权限，也不改变 reactor 连接数、出站连接数或异步操作并发上限。每个 Actor 最多持有 16 个监听器和 1,024 条连接。每个监听器基础预留 2 KiB，每条连接基础预留 4 KiB，写队列和系统内存另计。

显式授予 `--host-io io.tcp.listen` 后，CLI 按每个配置的 socket 至少 16 KiB 和一条消息设置运行时、租户共享额度上限，不预分配。声明监听能力的子 Actor 进程上限为 16 MiB，消息和请求各不超过 1,024，且受 `--messages` 和 `--requests` 约束。异步驱动默认仍允许 1,024 个并发操作。建立订阅和异步写需要请求槽，空闲订阅不占用请求槽。

连接上限用于准入，连接槽按需增长，不预留等量容量。实际能维持多少连接取决于进程文件描述符上限、内核套接字内存以及租户和运行时共享的字节预算。需为监听器、唤醒管道、文件和出站连接留出描述符。单独调高 `--max-connections` 不会增加这些预算。

每个分片按页存储套接字，每页最多 1,024 个槽位。接入首条连接时按连接上限预留页目录。除保留第一页供复用外，空页会归还槽位存储；页目录保留代次计数器。新连接共用已计费的槽位表，可读时才需要独立资源账户。2 MiB 是单连接的额度上限，不是预分配量。准入失败时，分片会尝试返回 `resource_exhausted`（HTTP 503）并关闭该连接。[长连接容量测试](../benchmarks/profiling.md)与并发请求吞吐测试应分开进行。

JSON-RPC TCP/stdio 单行上限为 64 KiB；HTTP 请求体默认 64 KiB、响应默认 128 KiB，均可通过 `--http-max-body-bytes` 与 `--http-max-response-bytes` 调高至 4 MiB（缓冲区按需扩容并在请求结束后收缩至 8 KiB）。多个入口实例各自保存状态。[按键路由](serve.md) 为每个 HTTP 请求选择入口，不会成倍增加共享的 Actor、请求或连接上限。

出站 `io.tcp` 写入使用有所有权的只读分段 `IoBuf`（最多 16 段），直接复用不可变 `SharedBytes` 底层存储而非为每个任务复制载荷；对超大底层上的小切片自动压缩以免钉住整块缓冲，并按驱动限制在途写入字节上限（默认 16 MiB）。普通 TCP 使用跨段向量写入（`write_vectored`），TLS 路径按 4 KiB 分片有界复制。写入缓冲区与在途写入配额在写入完成时立即释放，并在超时、取消、断连或 Actor 退出时完整回收。

## 调度器限制

单个调度器的 `SchedulerConfig::capacity` 最多 `2,097,152` 个 Actor 槽位，请求表最多 `16,384` 项。每个资源账户的字节最多记录 `256 GiB`、在途消息最多 `67,108,863`、进程与请求各最多 `4,294,967,295`：字节与消息共用一个打包原子字，进程与请求共用另一个，共享的运行时与租户账户用 16 个分片缓存字节、消息与请求配额。超出这些宽度的上限会被饱和截断。每个 Actor 的 `Slot`、`FastSlot` 以及 `SlotPool`（空闲/存活位图、代次数组与上层申领摘要位图）均按每段 1,024 项在首次使用时分配，启动成本仅为首段加上紧凑的段目录与摘要位图（每 1,024 个配置槽位约 24 B），不再按容量上限预分配整张表。每个 worker 最多同时持有 `16,384` 个挂起任务（各占一个协程栈）。定时器与 monitor 上限由 `SchedulerConfig::max_timers` / `max_monitors` 控制（默认各 `1,024`，可随大规模 Actor 集群调高），邮箱容量由所属进程的消息配额决定。宿主回复表和各非空 `RequestHub` 分片各预分配最多 64 个槽，之后按 64 项分段申请配额，末段按实际长度计费。段保留到表销毁，扩容失败不会占用空闲位。
