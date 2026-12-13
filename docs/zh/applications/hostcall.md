---
order: 5
---

# Hostcall 宿主能力

Actor 通过 `hostcall(capability, payload, timeout_ms) -> bytes`（`EFFECT_HOSTCALL`）调用显式授权的宿主能力。运行时检查载荷与响应上限，在调用方 `AotHeap` 中返回受管 `bytes`。原生回调（包括内置的 `clock.now_ms`）直接在 Actor worker 上执行，不持有调度器全局锁。只应注册短时、有界、非阻塞的回调；阻塞 I/O 会拖住同一 worker 上的其他 Actor。调用前后检查超时与取消，回调内部也可主动检查，但运行时无法强制打断原生代码或撤销宿主副作用。需要等待的操作应交给独立服务，通过异步消息交互。

## 授权能力

```rust
handle.grant_actor_capability(pid, "clock.now_ms")?;
```

```wings
on now -> int => hostcall("clock.now_ms", b"", 1000).i64_at(0)
```

内置时钟返回 8 个大端字节。自定义能力先通过 `register_host_capability` 注册，再授权。仅设置 `--trusted` 不代表授予能力。

## 异步 I/O

Rust 宿主可通过 `register_async_capability` 和 `submit_async_io` 提交任务，用 `(int, int, bytes)` 单向消息接收结果。排队时间可能超过超时设置。

> TODO：打通 Wings 语言侧异步能力调用，补充完成消息投递失败的处理方式。
