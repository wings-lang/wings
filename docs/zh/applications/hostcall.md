---
order: 5
---

# Hostcall 宿主能力

Actor 通过 `hostcall(capability, payload, timeout_ms) -> bytes`（`EFFECT_HOSTCALL`）调用显式授权的宿主能力。运行时检查载荷与响应上限，在调用方 `AotHeap` 中返回受管 `bytes`。原生回调（包括内置的 `clock.now_ms`）直接在 Actor worker 上执行，不持有调度器全局锁。只应注册短时、有界、非阻塞的回调；阻塞 I/O 会拖住同一 worker 上的其他 Actor。调用前后检查超时与取消，回调内部也可主动检查，但运行时无法强制打断原生代码或撤销宿主副作用。需要等待的操作应使用异步宿主调用。

## 授权能力

两种宿主调用都使用字符串字面量指定能力。在每个包的 `wings.json` 中仅声明直接调用的能力，例如 `"requires": ["clock.now_ms"]`，缺少声明时报 `M013`。无清单的独立源码直接推导需求。产物按 Actor 记录能力名和驱动类型，构建时逐项报告。多写声明不会额外授权。

派生前先注册驱动并配置调度器策略。CLI 在开始服务前检查包内所有 Actor，派生和重启只绑定目标 Actor 所需的能力。在 `serve`、`wings run . --` 或独立程序后加 `--host-io clock.now_ms` 即可允许使用时钟。标量 `wings-vm run` 不提供驱动授权。

```rust
handle.grant_default_capability("clock.now_ms");
handle.validate_capabilities(&module)?;
```

```wings
on now -> int => hostcall("clock.now_ms", b"", 1000).i64_at(0)
```

内置时钟返回 8 个大端字节。自定义能力先通过 `register_host_capability` 注册，再授权。仅设置 `--trusted` 不代表授予能力。

## 异步 I/O

阻塞操作应放在异步驱动池执行，绝不在 Actor worker 内联阻塞。Actor 通过 `hostcall_async(capability, payload, timeout_ms, then: handler)`（`EFFECT_ASYNC_HOSTCALL`）提交任务，提交本身立即返回一个 `req` 能力值：

```wings
actor Agent {
  state pending: req? = null

  on ask(text: str) {
    pending = hostcall_async("io.http", text.bytes(), 30_000, then: io_done)
  }

  on reply io_done(id: req, res: Reply<bytes>) {
    match res {
      Reply::Ok(body) => { /* response bytes */ },
      Reply::Timeout => { /* the request exceeded timeout_ms */ },
      Reply::Cancelled => { /* id.cancel() fired first */ },
      _ => { /* driver rejection, panic, or quota failure */ }
    }
  }
}
```

`then:` 处理器必须是不带上下文参数的 `on reply` 完成处理器 `(id: req, res: Reply<bytes>)`；响应字节作为 `Ok` 载荷到达，关联使用 `id`，即提交时返回的同一个 `req` 值。超时与取消复用 `.ask` 的请求表机制：即使原生任务仍在执行，请求表也会在 `timeout_ms` 到期时按超时完成；`id.cancel()` 则立即以 `Reply::Cancelled` 完成。两种情况下驱动迟到的完成通知都会被丢弃，每个被接受的提交恰好投递一次完成消息。原生任务本身不可中断：协作式能力通过 `HostcallContext` 观察 Actor 的取消标记与截止时间；永不返回的能力会像永不回复的 `.ask` 目标一样泄漏其请求槽位。由于异步完成不携带上下文参数，带额外上下文参数的完成处理器会被拒绝。

Rust 宿主通过 `handle.register_async_capability(...)` 注册实现，也可以直接调用 `handle.submit_async_io(pid, callback, capability, payload, timeout, max_steps)` 提交任务，返回编码后的请求能力值。注册不等于授权：Actor 调用未注册或未授权的能力会在提交边界以 `HostcallRejected` 失败，且不会投递完成消息。

## 原生函数与外部进程端口

在 Actor 内用 `native 别名(链接库, 头文件名)` 绑定可信系统库。下面的声明使用 `<math.h>` 和 `-lm`。包须在 `wings.json` 写入 `"requires": ["native.numbers"]`。只有实际调用的别名才会参与链接。别名、库名、头文件名（不含 `.h`）和符号必须是以字母开头的简单 ASCII 标识符。应用内同名别名的声明必须一致。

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

## 内置 `io.http` 能力

`io.http` 是一个有界的纯 HTTP/1.1 客户端；CLI 在 `serve` 传入 `--host-io io.http` 时将其注册到异步驱动池。Rust 宿主可以用 `register_async_capability(Arc::new(HttpIoCapability))` 加授权手动接线。载荷与响应均为规范化 JSON 文本：

- 载荷：`{"method": "POST", "url": "http://host/path", "body": "..."}`——`method`（`GET`/`POST`/`PUT`/`PATCH`/`DELETE`/`HEAD` 之一）与 `body` 可选，默认 `GET` 与空串；`url` 上限 2,048 字节，body 上限 48 KiB。
- 响应：`{"status": 200, "body": "..."}`——body 是 JSON 字符串；JSON 文档正文需要对该字符串再执行一次 `json::parse` 嵌套解码。

实现刻意保持严格：仅支持 `http` 方案（TLS 是明确的延后边界——服务应放在回环地址或终止 TLS 的代理之后）、不支持重定向、不复用连接、不支持自定义请求头、响应正文必须是 48 KiB 内的合法 UTF-8。请求始终携带 `Connection: close`，因此无长度响应按连接关闭读取。每个阶段在 20 毫秒粒度之间检查请求的截止时间与取消标记，遵循上一节的协作规则。

## 本地日志：`io.journal`

`serve --journal-dir DIR` 为实际需要日志的 Actor 启用这项异步能力。每个可信应用应使用单独的本地私有目录，启动前需先创建目录。第二个服务进程不能同时锁定该目录。单独使用 `--trusted` 和 `--host-io io.http` 不授予存储权限。Rust 宿主可注册 `JournalCapability::open(path)`，再单独授权 `io.journal`。

通过 `hostcall_async` 发送 JSON 字节。Actor 只指定流编号（`1..=65535`），不传文件路径。

- 读取 `{"stream":1}`。新流返回 `{"revision":0,"snapshot":null,"events":[]}`。
- 追加 `{"stream":1,"expected":0,"event":{"delta":2}}`。版本必须匹配。成功后版本加一，返回字节 `ok`。
- 压缩并追加 `{"stream":1,"expected":1,"snapshot":{"total":2},"event":{"delta":3}}`。快照表示版本 1 的状态，替换旧快照和事件列表；新事件是恢复时要回放的第一条事件。快照和事件的格式由应用定义，事件按顺序回放。

每条记录最多保留 32 个事件，含外层字段的 JSON 不超过 64 KiB。事件不能是 `null`。驱动串行写入，先将带校验和的临时文件刷盘，再原子替换流文件并同步目录。版本冲突、文件损坏或超限会导致调用失败。丢失确认或超时不能说明写入是否生效，应重新读取后再继续。不要删除流文件，文件缺失表示新流。本地应用日志不能替代备份，也无法与外部 HTTP 服务组成原子事务。

[AI Agent 会话](../examples/agent.md)示例组合使用了这两项能力。

