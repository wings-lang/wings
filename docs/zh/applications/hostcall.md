---
order: 5
---

# Hostcall 宿主能力

Actor 通过 `hostcall(capability, payload, timeout_ms) -> bytes`（`EFFECT_HOSTCALL`）调用显式授权的宿主能力。运行时检查载荷与响应上限，在调用方 `AotHeap` 中返回受管 `bytes`。原生回调（包括内置的 `clock.now_ms`）直接在 Actor worker 上执行，不持有调度器全局锁。只应注册短时、有界、非阻塞的回调；阻塞 I/O 会拖住同一 worker 上的其他 Actor。调用前后检查超时与取消，回调内部也可主动检查，但运行时无法强制打断原生代码或撤销宿主副作用。需要等待的操作应使用异步宿主调用。

## 授权能力

```rust
handle.grant_actor_capability(pid, "clock.now_ms")?;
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

## 内置 `io.http` 能力

`io.http` 是一个有界的纯 HTTP/1.1 客户端；CLI 在 `serve` 传入 `--host-io io.http` 时将其注册到异步驱动池（同一标志在调度器范围授权；授权之前已派生的 Actor 保留其冻结副本）。Rust 宿主可以用 `register_async_capability(Arc::new(HttpIoCapability))` 加授权手动接线。载荷与响应均为规范化 JSON 文本：

- 载荷：`{"method": "POST", "url": "http://host/path", "body": "..."}`——`method`（`GET`/`POST`/`PUT`/`PATCH`/`DELETE`/`HEAD` 之一）与 `body` 可选，默认 `GET` 与空串；`url` 上限 2,048 字节，body 上限 48 KiB。
- 响应：`{"status": 200, "body": "..."}`——body 是 JSON 字符串；JSON 文档正文需要对该字符串再执行一次 `json::parse` 嵌套解码。

实现刻意保持严格：仅支持 `http` 方案（TLS 是明确的延后边界——服务应放在回环地址或终止 TLS 的代理之后）、不支持重定向、不复用连接、不支持自定义请求头、响应正文必须是 48 KiB 内的合法 UTF-8。请求始终携带 `Connection: close`，因此无长度响应按连接关闭读取。每个阶段在 20 毫秒粒度之间检查请求的截止时间与取消标记，遵循上一节的协作规则。

端到端用法见 [AI agent 会话](../examples/agent.md) 示例。

