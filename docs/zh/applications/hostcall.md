---
order: 5
---

# Hostcall 宿主能力

Actor 通过 `hostcall(capability, payload, timeout_ms) -> bytes`（`EFFECT_HOSTCALL`）调用显式授权的宿主能力。运行时检查载荷与响应上限，在调用方 `AotHeap` 中返回受管 `bytes`。原生回调（包括内置的 `clock.now_ms`）直接在 Actor worker 上执行，不持有调度器全局锁。只应注册短时、有界、非阻塞的回调；阻塞 I/O 会拖住同一 worker 上的其他 Actor。调用前后检查超时与取消，回调内部也可主动检查，但运行时无法强制打断原生代码或撤销宿主副作用。需要等待的操作应使用异步宿主调用。

## 授权能力

两种宿主调用都使用字符串字面量指定能力。编译器从每个 Actor 的源码推导能力，清单中不再声明能力列表。不同命令对应三种审计口径：

- **包审计视图（`wings fetch --add/--update`）**：扫描各已解析包内的 `.wings` 源码（包含不可达 Actor 和测试，跳过 `vendor`、`target`、`.git` 及含独立 `wings.json` 的嵌套包）；无法静态确定或非法的字面量能力名会显式记为 `<unknown>` / `<invalid>`，不会静默忽略。
- **包检查视图（`wings check --capabilities`）**：输出所选包自身 Actor 推导出的宿主调用（库包包含所有声明的 `exports`，不含依赖包），便于在不构建应用时检查。
- **产物视图（`build`、`build-app`、`build-exe`、`--explain`）**：仅报告可达性裁剪后保留 Actor 的能力需求、保留路径与对应链接驱动。

推导结果不授予权限，运行时仍须显式授权。

派生前先注册驱动并配置调度器策略。CLI 在开始服务前检查包内所有 Actor，派生和重启只绑定目标 Actor 所需的能力。在 `serve`、`wings run . --` 或独立程序后加 `--host-io clock.now_ms` 即可允许使用时钟。标量 `wings-runtime run` 不提供驱动授权。

```rust
handle.grant_default_capability("clock.now_ms");
handle.validate_capabilities(&module)?;
```

```wings
on now -> int => hostcall("clock.now_ms", b"", 1000).i64_at(0)
```

内置时钟返回 8 个大端字节。自定义能力先通过 `register_host_capability` 注册，再授权。仅设置 `--trusted` 不代表授予能力。

## 时间与结构化日志

`clock.now_ms` 返回 Unix 墙钟毫秒数，可能跳变。计算耗时应从同一个宿主能力注册表读取两次 `clock.monotonic_ms` 并相减。重建注册表会重置单调时钟起点。两种能力分别授权，都要求空载荷和至少 8 字节的响应额度，用 `.i64_at(0)` 解码。

纯计算的 [UTC 库](../../../examples/standard/datetime.wings) 通过 `utc_midnight(year, month, day)` 将公历日期换算为零点毫秒数，`utc_text(ms)` 把毫秒数格式化为 UTC 时间。支持公元 1 到 9999 年，非法日期和越界时间返回 `null`，不处理本地时区或闰秒。

用 `wings run examples/structured-log.wings -- --host-io clock.now_ms,clock.monotonic_ms,log.json` 运行[日志示例](../../../examples/structured-log.wings)。应用定义字段并用 `json::encode` 编码。通过 `hostcall_async("log.json", line, 1s, then: written)` 提交单个 UTF-8 JSON 对象（最多 4,096 字节，不允许未转义的回车或换行）。有界异步驱动池向标准错误写一行，成功后回复空字节序列。超时不能撤销已经写出的日志，不保证跨请求的写入顺序。嵌入式宿主先注册异步驱动 `LogCapability`，再授权。

## 随机字节与只读配置

`rand.bytes` 是同步宿主能力，通过 `--host-io rand.bytes` 授权（`build-exe` 按需链接 `random` 驱动）。载荷为 2 字节大端长度，范围 `1..=1,024`（如 `<<16:u16be>>`）；运行时经 `Process -> Tenant -> Runtime` 三级准入分配响应，并使用系统级 CSPRNG（`aws-lc-rs`）填充随机字节。在确定性测试模式下（`wings test --seed` 或虚拟时钟），`rand.bytes` 自动切换为种子驱动的确定性伪随机流以保证测试可复现。可使用纯 Wings 的 [uuid_v4](../../../examples/standard/uuid.wings) 将 16 字节随机数格式化为 RFC 4122 v4 UUID 字符串。

`config.get` 是只读同步配置与密钥能力（`build-exe` 按需链接 `config` 驱动），避免把整个宿主环境变量暴露给业务代码。启动时通过 `--config-env NAME`（可重复，白名单读取指定环境变量）和/或 `--secrets-dir DIR`（加载挂载目录内的普通非隐藏文件，自动剥离末尾单个 `\n` 或 `\r\n`，拒绝符号链接）构建不可变快照。传入任一 `--config-env` 或 `--secrets-dir` 即授予 `config.get`；始终拒绝 `WINGS_ADMIN_TOKEN` 与 `WINGS_ADMIN_*` 前缀，键名须匹配 `[A-Za-z0-9._-]`（1–128 字节），跨来源重名键在启动时报错；快照上限为 256 个键、单值 16 KiB、总计 256 KiB，释放时对敏感内存执行清零。调用 `hostcall("config.get", key.bytes(), 1s)`：缺失返回 `<<0:u8>>`，命中返回 `<<1:u8, value...>>`。

## 异步 I/O

`serve --io-workers N`（`SchedulerConfig::io_workers`，默认 1，范围 1 至 8）设置 `io.tcp` 与 `io.tcp.listen` 按需共享的 TCP 驱动池线程数。只要链接了任意 TCP 驱动，调度器启动时为每个额外线程预留 2 MiB 栈配额。出站与入站能力仍各自独立授权与计数。该选项不授予能力，不改变套接字或在途数量上限，也不调整 JSON-RPC 监听器的 `--reactors`。

阻塞操作应放在异步驱动池执行，绝不在 Actor worker 内联阻塞。Actor 通过 `hostcall_async(capability, payload, timeout_ms, then: handler)` 或 `hostcall_async(capability, payload, timeout_ms, then: handler(ctx1, ...))`（`EFFECT_ASYNC_HOSTCALL`）提交任务，提交本身立即返回一个 `req` 能力值：

```wings
actor Agent {
  state pending: req? = null

  on ask(conn: int, text: str) {
    pending = hostcall_async("port.echo", text.bytes(), 30_000, then: io_done(conn))
  }

  on reply io_done(id: req, conn: int, res: Reply<bytes>) {
    match res {
      Reply::Ok(body) => { /* response bytes */ },
      Reply::Timeout => { /* the request exceeded timeout_ms */ },
      Reply::Cancelled => { /* id.cancel() fired first */ },
      _ => { /* driver rejection, panic, or quota failure */ }
    }
  }
}
```

`then:` 处理器必须是 `on reply` 完成处理器 `(id: req, ctx..., res: Reply<bytes>)`，复用 `.ask` 的回调上下文机制：响应字节作为 `Ok` 载荷到达，捕获的上下文参数（`int`、`bool`、`pid`、`str`、`bytes`、`json`）在成功、超时、取消和失败路径上都会一并送达，便于在异常分支关联原句柄执行清理。超时与取消复用 `.ask` 的请求表机制：即使原生任务仍在执行，请求表也会在 `timeout_ms` 到期时按超时完成；`id.cancel()` 则立即以 `Reply::Cancelled` 完成。两种情况下驱动迟到的完成通知都会被丢弃，每个被接受的提交恰好投递一次完成消息。若提交本身在边界被拒绝（例如未授权能力或请求配额不足），则不会触发回调。原生任务本身不可中断：协作式能力通过 `HostcallContext` 观察 Actor 的取消标记与截止时间；永不返回的能力会像永不回复的 `.ask` 目标一样泄漏其请求槽位。

Rust 宿主通过 `handle.register_async_capability(...)` 注册实现，也可以直接调用 `handle.submit_async_io(pid, callback, capability, payload, timeout, max_steps)` 提交任务，返回编码后的请求能力值。注册不等于授权：Actor 调用未注册或未授权的能力会在提交边界以 `HostcallRejected` 失败，且不会投递完成消息。

## 原生函数与外部进程端口

在 Actor 内用 `native 别名(链接库, 头文件名)` 绑定可信系统库。下面的声明使用 `<math.h>` 和 `-lm`。编译器从 `native_async` 调用推导 `native.<别名>` 需求，只有实际调用的别名才会参与链接。别名、库名、头文件名（不含 `.h`）和符号必须是以字母开头的简单 ASCII 标识符。应用内同名别名的声明必须一致。

```wings
actor Calculator {
  native numbers(m, math) {
    fn power(float, float) -> float = pow
  }
  state result = "idle"
  on start { native_async(numbers::power(2.0, 3.0), 5s, then: done); }
  on reply done(id: req, reply: Reply<bytes>) {
    result = match reply { Reply::Ok(data) => data.to_str(), _ => "failed" }
  }
  on status -> str => result
}
```

运行双库示例：`wings run examples/native.wings -- --native numbers --native strings`。发送 `{"message":"start","args":[]}`，再用 `{"message":"status","args":[]}` 轮询，完成后返回 `5`。构建机需要宿主 C 编译器、开发头文件和可链接的库。部署目录产物时一并复制生成的 `native-port`。`build-exe` 将入口链接进可执行文件并启动自身的另一个进程。目标机仍须提供所需系统动态库。

| 声明 | 含义 |
|---|---|
| `int`、`i32`、`float`、`str`、`bytes` | Wings 实参：64 位有符号整数、检查范围的 32 位有符号整数、有限双精度浮点数、不含 NUL 的 UTF-8 字符串、原始缓冲区。缓冲区仅在调用期间有效。 |
| `len`、`config`、`nil`、`constant<NAME>` | 隐式参数：前一个字符串或缓冲区的字节数、`--native alias=value` 传入的部署文本（省略时为空）、空指针或头文件常量。配置在进程参数中可见，不要放入密钥。 |
| `resource<T>`、`out<T>`、`borrow<T>`、`take<T>` | 每个 C 类型声明一个初始为空的指针槽。可传出地址初始化、借用已有指针，或在释放调用中取走指针。裸指针不进入 Wings，生命周期和释放操作由包作者声明。 |
| `tail` | 给字符串解析函数传入 `const char **` 结束指针。有非空白残余时调用失败并关闭会话。 |
| 返回值 | `Reply<bytes>` 携带八字节大端 `int`、十进制文本 `float`、去掉终止符的 `str`、用同一组非消耗性参数调用长度函数得到的 `bytes<size_fn>`，或 `void` 的空载荷。 |

已有可信程序可声明 `port.echo`，调用 `hostcall_async("port.echo", payload, 5s, then: done)`，并授权 `--port echo=/绝对路径/程序`。不经过 shell，子进程通过标准输入输出收发帧，每帧为四字节无符号大端长度加最多 64 KiB 数据。生成的原生调用也受此限制，编码开销计入上限。

端口使用异步驱动池，每个 Actor 的每个别名按需启动独立子进程。同一子进程应串行调用，并发调用可能失败。交换中断、帧异常或连接断开时丢弃会话，失败后需重新打开资源。取消不能撤销已提交的副作用。Actor 退出会释放会话。每项注册最多 32 个子进程，每个子进程在 Actor 账本预留 2 MiB；这不是操作系统内存上限。只构建和运行可信代码：编译器校验声明，不保证外部 ABI 正确或行为安全，子进程也不是安全沙箱。暂不支持通用回调、任意指针运算或自定义编译参数。

## 出站 TCP：`io.tcp`

`--host-io io.tcp` 允许声明该能力的 Actor 主动连接 TCP 地址，不会开启监听端口。授予 `io.tcp` 时必须显式通过 `--tcp-allow <rule,...>` 指定目的地策略（例如 `--tcp-allow public-only,api.example.com:443,*.internal.test:8080,10.0.0.0/8:9000` 或 `[::1/128]:9001`）；即使需要不限目标也必须显式传入 `--tcp-allow '*'`，缺策略会在启动时直接失败。每次建立新连接前，运行时都会先做 DNS 解析，逐一校验解析出的 IP 是否满足域名/CIDR/端口规则（启用 `public-only` 时拒绝私网、回环、链路本地及 IPv4 映射私网地址），仅向通过校验的地址建连，并在拦截时递增 `outbound_tcp_denied` 指标。Rust 宿主使用 `handle.grant_default_capability("io.tcp")` 与 `handle.set_outbound_tcp_policy(...)`（设置后固定至进程退出），也可通过 `ActorSpawnPolicy::outbound_tcp_policy` 为单个模块收窄目的地（派生与监督重启时始终与部署上限取交集，不得扩大权限）。每个调度器按需启动一个网络事件循环，连接、读写不占用阻塞驱动池，域名解析使用受限的阻塞线程。

`hostcall_async` 的载荷以两个字节开头：Actor 私有通道号（0 到 255）和操作码。操作 `1`（新建）和 `2`（允许复用）后接八字节大端地址长度、UTF-8 的 `host:port` 和待发送字节，写完后返回最多 16 KiB 数据。操作 `0` 继续读取（`[lane, 0]` 或 `[lane, 0, cap:u32be]`，`cap` 范围 `1..=65,536`，默认 `16,384`），空结果表示 EOF；操作 `3` 关闭通道。操作 `6`（`WRITE_ONLY`：`[lane, 6, data...]`）向已打开通道只写不读并返回空字节；操作 `7`（`OPEN_WRITE`：`[lane, 7, flags:u8, addr_len:u64be, addr, data...]`，`flags` 第 0 位表示允许复用、第 1 位表示启用 TLS）打开或复用通道并仅执行写入、返回空字节，便于分片流式发送大请求体（如 HTTP 分块上传、Redis 命令或 PostgreSQL 帧）后再用操作 `0` 增量读取。每条通道同时只能有一次操作，取消、超时、Actor 退出或空闲 30 秒会释放连接。每个调度器默认最多 1024 条出站连接。取消不能撤回已发送的数据。

显式授权 `--host-io io.tcp` 后也可使用 TLS。操作 `4` 新建 TLS 连接，操作 `5` 复用同一地址的 TLS 连接，操作 `8`（`TLS_UPGRADE`：`[lane, 8]`）可在已有明文通道上原地执行 STARTTLS 升级（例如 PostgreSQL `SSLRequest`）。操作 `4` 和 `5` 的地址与载荷布局不变。宿主用内置 Web PKI 根证书校验证书链，并在发送业务数据前核对域名或 IP 地址，不回退到明文。每个 TLS 连接向 Actor、租户和运行时三级预留 256 KiB（操作 `8` 在握手前补齐高于明文连接的 `252 KiB` 差额配额，失败时原子回滚）。连接、握手、写入和读取受同一次调用的截止时间与取消约束。握手失败会释放连接；写入后超时不能说明对端是否已处理请求。

[Agent 示例](../examples/agent.md)处理明文或 TLS 上的 HTTP/1.1、连接复用、Content-Length、分块和读到 EOF 的响应。URL 上限 2048 字节，响应头上限 8 KiB，正文上限 48 KiB，总报文上限 64 KiB。不自动重定向或重试。

## 入站 TCP：`io.tcp.listen`

`--host-io io.tcp.listen` 向声明该能力的 Actor 授予显式入站 TCP 监听能力，让独立 Wings 包或应用实现服务端 HTTP、SSE 与 WebSocket，而无需将业务协议写入调度器。运行时不向应用暴露原始文件描述符，按 Actor 校验监听器和连接句柄的归属与代次，为每条连接设置 64 KiB 写队列上限，并在断开、取消或 Actor 退出时自动退还连接配额与字节预留。

载荷首字节编码操作码：

- `1`（绑定）：8 字节大端地址长度 + UTF-8 `ip:port`；返回 8 字节监听器句柄 + 2 字节大端实际端口。
- `2`（接入）：8 字节监听器句柄；返回 8 字节连接句柄。
- `3`（分段读）：8 字节连接句柄 + 可选 4 字节读取上限（最大 16 KiB）；在分配缓冲区和消费套接字数据前先通过 `Process -> Tenant -> Runtime` 预留完整缓冲区（`read_cap + 9` 字节），读取成功时连同预留一并移交给回复且不重复记账，超时、取消、EOF 或 Actor 退出时完整退账。返回 1 字节状态（`0` 正常、`1` 已断开）+ 8 字节句柄 + 读取字节。
- `4`（写）：8 字节连接句柄 + 待写字节；返回 1 字节状态（`0` 正常、`1` 已断开、`2` 写队列满/背压）+ 8 字节句柄。
- `5`（等待可写）/ `6`（等待断开）：8 字节连接句柄；在写队列回落到低水位或对端断开时通知所属 Actor。
- `7`（关闭连接）/ `8`（关闭监听器）：8 字节句柄；释放资源并递增槽位代次，防止旧句柄写入复用后的连接槽。
- `9`（事件订阅）：8 字节连接句柄 + UTF-8 单向处理器名（`on handler(frame: bytes)`）。提交后立即返回 `[0, handle]` 并释放请求表槽位，由后台轻量读取任务持续将可读数据（`[0, handle, data...]`）与断开事件（`[1, handle]`）直接推入目标 Actor 邮箱，使长连接事件监听不再受调度器 16,384 请求槽上限约束。

操作超时或取消只结束该次待决操作，不会隐式关闭连接。是否调用操作 `7` 关闭连接由上层协议逻辑决定（例如握手首读超时后，通过 `then: on_read(conn)` 回调上下文关闭对应句柄）。针对旧代次句柄的重复关闭和迟到回调不会影响复用同一槽位的新连接。

写入成功时数据可能仍在队列中。驱动在可写时自动排空，无需再次写入；排空后释放缓冲区并退还预留。状态 `2` 表示本次写入的字节均未接纳，等待操作 `5` 后重试原数据。写成功不代表客户端已收到。

`examples/http-sse-server.wings` 按监听器拆分订阅，按连接维护有界待写缓冲（单连接上限 `32 KiB`、单分片上限 `256 KiB`），每分片至多 8 个在途写；遇到状态 `2` 仅暂停该连接等待可写后按序重试，超限时主动断开慢端，避免单条慢连接阻塞其他正常订阅者。`examples/ws-echo-server.wings` 通过回调上下文在首读、握手写入或订阅失败时回收连接，握手成功后订阅事件并跨 TCP 读块重组不超过 4 KiB 的带掩码文本帧。固定的握手响应仅用于[本地探针](../benchmarks/profiling.md)，不是完整的 WebSocket 实现。

## 本地原子存储：`io.store`

`serve --store-dir DIR` 为实际需要持久化记录的 Actor 启用这项异步能力。每个可信应用应使用单独的本地私有目录，启动前需先创建目录。第二个服务进程不能同时锁定该目录。单独使用 `--trusted` 和 `--host-io io.tcp` 不授予存储权限。Rust 宿主可注册 `StoreCapability::open(path)`，再单独授权 `io.store`。

通过 `hostcall_async` 发送 JSON 字节。Actor 只指定键编号（`1..=65535`），不传文件路径。

- 读取 `{"key":1}`。不存在的键返回 `{"revision":0,"value":null}`。
- 条件替换 `{"key":1,"expected":0,"value":{"total":2}}`。`expected` 必须与当前版本匹配，且 `value` 不能为 `null`；成功后版本加一并返回字节 `ok`。

单条记录含外层封装的 JSON 不超过 64 KiB。事件日志、快照与压缩等业务策略由上层库基于 `io.store` 自行构建。驱动按 64 个键锁分片串行化更新，先写入并刷盘带校验和的按键临时文件，再原子替换记录文件并同步目录。版本冲突、文件损坏或超限会导致调用失败。丢失确认或超时不能说明写入是否生效，应重新读取后再继续。不要手动删除记录文件，文件缺失视为版本 0。取消在途 `hostcall_async` 请求会触发该请求的独立取消令牌，使排队中的任务直接跳过执行，执行中的协作型能力可尽早退出。

[AI Agent 会话](../examples/agent.md)示例组合使用了这两项能力。

