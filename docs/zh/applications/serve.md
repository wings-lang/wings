---
order: 3
---

# HTTP 与 TCP 服务

> **部署信任模型**：Wings Runtime 直接执行本机原生机器码，**不是安全沙箱**。W^X 模块映射、ABI 检查与 Actor/租户/运行时三级资源配额用于防止误用导致的资源失控与账本泄漏，不能隔离任意恶意原生代码。运行不可信模块时必须置于操作系统沙箱（容器、微虚拟机、seccomp/seatbelt）中，跨信任域应使用独立的 `wings-runtime` 进程隔离。

`serve` 接受单模块产物或应用包。每个进程选择一种接入方式。

只有声明为 `pub on` 的入口处理器才能通过外部 RPC（`--http`、`--tcp` 或 `stdio`）调用，且默认全部关闭。启动时需通过 `--rpc handler1,handler2` 或在 `wings.json` 中声明 `"rpc": ["handler1", "handler2"]` 显式放行。当应用包已内嵌 `rpc` 列表时，`--rpc` 只能缩小放行范围。系统处理器（`on reply`、`on down`、`on stop`）与私有 `on` 处理器不可对外暴露。

## HTTP RPC

[启动本地 HTTP 服务](../getting-started/http.md)

`serve` 的 JSON 参数列表遵循 handler 的源码签名。每个 `struct` 参数接收一个 JSON 对象，并按声明中的字段名解码；不接受把结构体字段直接平铺到参数列表。清单格式变更后需要重新构建原生产物。

直接 HTTP 服务会校验 `Host`：只接受该连接所在 socket 的本机 IP/端口（另允许 `localhost`）；若请求携带 `Origin`，必须与 `Host` 同源；POST RPC 必须使用 `application/json`（允许 `charset=utf-8` 等参数）。这些检查用于降低浏览器跨站请求与 DNS rebinding 风险，但不等于身份认证：监听地址应位于可信网络边界，或由带认证的反向代理承接访问；代理需保留或改写为直接监听器接受的 `Host`。

## 按业务 ID 路由

通过 `--http-route lookup:Actor:handler,other` 启用 `POST /lookup/<整数>/<handler>`。例如，[Wings Rooms](../examples/rooms.md) 使用 `rooms:Room:join,leave,members`。向 `/rooms/42/join` 提交 `[7]` 时，入口 Actor 先执行 `rooms(42)`，查到的 `Room` 再执行 `join(7)`。客户端直接收到第二次调用的回复。入口的其他方法仍使用原路径。

应用包路由使用应用入口文件公开的名字。启动 Actor 自动导出。要公开其他 Actor，需在入口文件用 `pub` 声明，或用 `pub import "./room" { Room }` 转导出。若写成 `Room as ChatRoom`，路由中就用 `ChatRoom`。普通导入不开放路由。查询方法必须返回目标 Actor 对应的 `pid<T>` 或 `pid<T>?`，类型不匹配时服务会在监听前报错。应用包格式已升级至 10，旧应用包和独立可执行文件需重新构建。

在应用 `wings.json` 声明 `"http_route": "rooms:Room:join,leave,members"` 后，构建时将查找方法和处理器索引编进应用包。使用 `--http` 时默认启用该表，`--http-route` 只能缩小范围。路由表不会开启监听、认证调用方或隐藏其他入口方法。两种形式都能使用 `--route-messages`。

多入口使用 PID 路由时必须加 `--http-partition first-int`，没有 PID 路由时也能单独启用分片。设置 `--entry-instances N`（`N >= 2`）后，每个请求按 `key.rem_euclid(N)` 选择入口，复用连接也一样。例如 `-1` 选择第 `N - 1` 号入口。

- PID 路由取路径中的键，不取目标方法的参数。`/rooms/42/join` 的键是房间号 `42`，不是用户号 `7`。
- 直接调用入口方法（包括 JSON 信封）时，首个形参必须声明为 `int`，实参须为有符号 64 位整数。缺少键或键无效返回 HTTP 400。向 `/create` 提交 `[42, 32]` 与访问 `/rooms/42/join` 会命中同一入口。

分片不可用时返回 503，不会改投其他入口。改变 `N` 会重新映射键，不迁移状态。键只决定入口 Actor，不绑定 CPU。调度器可在 worker 之间迁移任务，同一 Actor 仍串行处理请求。

查找方法只接受一个 `int` 并返回 PID（`null` 对应 HTTP 404），不能通过 HTTP 直接调用。目标 Actor 仅开放列出的请求方法。运行时在投递前校验 PID 代次和目标模块。目标参数在查找后才解码，所以查找方法应只读。

两次请求均为非阻塞调用，共用 30 秒的截止时间。目标方法无参数且请求体为空、`[]` 或 `{}` 时，执行查找的 worker 可以复用同一个请求槽，直接投递第二条消息。每次请求仍会执行查找，两个 Actor 分别受自己的消息配额限制。超时不会撤回已投递的消息。这是 HTTP 入口能力，不改变语言的 `ask` 和自动回复规则。

与 `--http-route` 一起使用 `--route-messages 128`，可为按目标类型派生的每个子 Actor 设置消息上限，包括非 HTTP 消息。范围为 1–16,384。未指定时，子 Actor 从父级继承的消息上限最多为 16。`--messages` 控制入口 Actor，`--requests` 控制共享在途请求表。

`--spin-us 0..=1500` 限制调度 worker 处理完任务后的自适应空闲自旋窗口。HTTP 默认上限为 8 微秒，TCP 和标准输入默认上限为 1,500 微秒。设为 `0` 跳过自旋。较小的窗口可以节省突发流量间隙的 CPU，但可能增加唤醒延迟。调参时请在相同到达率下比较每个成功请求的 CPU 耗时和 P99。该选项不限制 CPU 配额或请求超时。

计算容量时要计入正在执行的消息、定时器和监控。例如，`Room` 执行 `start` 时至少需要 3 个名额，启动后监控和空闲定时器仍各占 1 个。扩大队列可吸收突发流量，但可能增加尾延迟，不会提高租户或运行时上限。

## 就绪、重启与过载

`GET /healthz` 检查 HTTP 服务是否存活。只有全部入口实例存活且调度器未进入排空状态时，`GET /readyz` 才返回 HTTP 200 和 `{"ready":true}`；否则返回 HTTP 503 和 `{"ready":false}`。就绪不保证邮箱还有空位。详细诊断路由（`/metrics`、`/faults`、`/info`）不在业务 `--http` 监听器上暴露，需按[指标与故障诊断](observability.md)通过独立 `--admin-http <ip:port>` 启用（非回环地址必须配置 `--admin-token` 或 `WINGS_ADMIN_TOKEN`）。

`--drain-timeout-secs <1..=300>`（默认 `5` 秒，仅搭配 `--http` 或 `--tcp`）设置收到首个 `SIGINT` 或 `SIGTERM` 后的优雅排水窗口。首次收到信号后，监听器停止接入新连接，`/readyz` 立即翻为 `503`，网络分片继续完成在途请求直至清空或超时。排空期间再次收到 `SIGINT` / `SIGTERM` 会立即强制退出。

TCP 和 HTTP 对每个故障入口分别计数，滚动 60 秒内最多重启 3 次。原有连接的后续请求会使用新入口。重启从初始状态开始，不重放请求。重启失败或超过上限后，该实例在服务重启前保持不可用，其他实例继续服务。标准输入不使用此监督策略。

Actor 不可用（`actor_unavailable`）、请求表已满（`request_table_full`）或配额耗尽（`resource_exhausted`，包括邮箱已满）时，HTTP 返回 503。定时器与监控也会预留消息配额。handler 执行失败返回 500，重试写操作前应确认原请求的副作用。

## TCP 与标准输入

```sh
wings-runtime serve --trusted target/session-bundle --tcp 127.0.0.1:9000 --rpc boot,status,dispatch
```

每行发送一个 JSON 对象，如 `{"message":"boot","args":[]}`。不传网络选项即使用标准输入。

`stdio` 是长驻 JSON Lines 会话：畸形 JSON、非法或未知 handler、背压、超时及 handler 失败都会针对当前输入行返回一条 `{"error": ...}`，随后继续处理下一行；stdin/stdout I/O 故障和本地资源初始化失败仍会终止进程。

## 本地存储与配置注入

使用 `--store-dir DIR` 向所有 Actor 授予[本地原子存储访问权限](hostcall.md)。应用需显式加载并恢复持久化状态，参见 [AI Agent 会话](../examples/agent.md)。仅靠入口监督不会恢复业务数据。

使用 `--config-env NAME` 和/或 `--secrets-dir DIR` 授予只读 [`config.get`](hostcall.md) 能力，以白名单方式注入环境变量与密钥文件。

## 长连接与 HTTP 载荷上限

`wings-runtime serve` 和编入监听器的独立二进制都可以在启动时传 `--max-connections 65536 --idle-timeout-secs 300`，这里显式写出了默认值。两个参数都要求使用 `--http` 或 `--tcp`。使用 `--http` 时，可通过 `--http-max-body-bytes`（默认 64 KiB，最高 4 MiB）与 `--http-max-response-bytes`（默认 128 KiB，最高 4 MiB）放宽 HTTP 请求体与 JSON 响应上限；连接读写缓冲区仅在大请求期间按需扩容并在请求结束后自动收缩至 8 KiB 并退账，不抬高空闲连接内存基线。请求或回复携带大载荷时需同步调大 `--message-bytes`。所有网络分片共用连接上限。达到上限时，监听器会尝试返回 `server_busy`（HTTP 503），然后关闭新连接。空闲连接不占用 `--requests` 在途请求槽或 `--messages` 邮箱容量。

空闲计时从接入开始，成功读写后重置，仅用于等待首帧或下一帧。半包未收齐和写入无进展仍按 30 秒超时，请求截止时间不变。每个分片每轮最多检查 128 条到期连接。实际回收可能比截止时间晚一个时钟刻度（250 毫秒），高负载时可能更久。资源要求见[配置与容量限制](limits.md)。

每个分片最多为 1,024 条最近激活的空闲连接保留完整读写状态。其余空闲连接只保留原描述符、连接计数票据和最后活动时间，不保留请求缓冲区。半包、在途请求和未写完的回复会保留状态直到处理完成或超时。切回紧凑存储不会重连，也不会重置空闲截止时间。

紧凑连接重新活跃时，分片可以复用一条空闲连接已计费的缓冲区容量。连接票据、描述符和超时时间仍归原连接所有。每个 HTTP 分片可保留一份已校验的简单 handler 路径 POST 请求头，最多 512 字节。本地地址及包含请求行在内的全部头部字节都相同时才复用校验结果。带查询参数、Origin、Cookie、Authorization 或未知字段的请求不使用这个缓存。每次都单独解析请求正文。

## Reactor 路由

TCP 和 HTTP 使用原生 `kqueue` / `epoll` 事件循环。`--reactors N` 指定网络分片数，默认与调度 worker 数相同。数量须满足 `1 <= entry-instances <= reactors <= workers <= 16`。例如 `--workers 2 --reactors 1` 保留两个 worker 执行 Actor，用一个网络线程处理所有连接。这样可能减少唤醒次数，但网络线程繁忙时也可能增加 P99。可用 [Rooms](../examples/rooms.md) 在相同到达率下对比。

HTTP 默认使用 `--http-mode split`，网络线程与 Actor 调度线程分开运行。使用 `--http-mode local` 时，每个 worker 同时轮询自己的套接字并调度 Actor。此模式默认一个 worker、一个入口，用 `--workers N` 启动 `N` 个这样的线程。不要传 `--spin-us`，`--reactors` 须省略或设为 `N`。所有 worker 共用一个调度器和请求表。截止时间线程和异步宿主驱动仍独立运行，因此该模式不等于进程级 CPU 配额。

本地请求唤醒空闲 Actor 时，调度器优先选择提交请求的 worker。路由直接转发时也优先使用当前 worker，除非负责查找的 Actor 仍在忙。其他 worker 仍可窃取排队任务。这个偏好不会把 Actor 绑定到线程，也不改变键所属的入口。

本地模式每轮最多执行 64 次调度，或在两次调度之间观察到已用时 100 微秒时返回网络循环。单次调度可能超过这个时间，抢占仍依赖原有切片预算和安全点。轮询等待会考虑下一个定时器，外部投递也会唤醒网络循环。邮箱、资源准入、路由和监督重启语义不变。处理时间短、并行工作少时可以尝试本地模式；计算密集或多个 Actor 同时繁忙时，建议对比分离模式。

连接按轮转方式分配。未启用 `--http-partition` 时，网络分片 `i` 使用入口 Actor `i % count`。各实例的 `state` 互相独立，因此多实例只适用于无状态或可分片的处理器，实例数也不能超过 `--actors`。每个分片使用带代次标签的连接槽、读游标帧切分、借用切片的 `JsonScratch` 解码和定向 `ReplyTable` 唤醒。在途回复轮询耗时为 `O(pending)`，每轮只读取一次时钟。

单 Actor 产物和应用包都限制连接数与请求体大小，支持将 JSON 参数展开为 `struct`、`str`、`bytes` 和 `[int]`，并流式序列化 JSON-RPC 回复。`--host-io io.tcp` 只向调用该能力的 Actor 授予[出站 TCP 能力](hostcall.md)。Actor 槽位默认 `256` 个（`--actors`，最多 `2,097,152`，同步放大租户进程、字节与消息上限），入口邮箱默认 `256` 槽（`--messages`），在途请求表默认 `1024` 槽（`--requests`，同时用于 Actor 级请求准入）。请求表满时返回 `request_table_full`，HTTP 状态码为 503。

[容量限制](limits.md)
