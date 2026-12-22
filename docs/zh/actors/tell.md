---
order: 3
---

# 单向消息 tell

`target.tell(msg(args...))` 发送异步单向消息。消息目标必须是静态类型化的 `pid<Actor>`：裸 `pid` 不携带 Actor 证据，对其直接使用 `.tell`、`.ask` 或 `.send_after` 会在编译期拒绝，而非隐式按当前 Actor 的 handler 表解析。类型化 pid 可隐式放宽存入裸 `pid` 绑定，但裸 `pid` 不可反向收窄为 `pid<Actor>`。

## 单向处理器

```wings
actor Inbox {
  state total = 0
  on add(value: int) { total += value }
  on enqueue { self.tell(add(1)) }
}
```

`on msg(args...) { ... }`（无 `->`）仅接收单向消息。

## 消息可见性

使用 `on` 声明的处理器默认私有：仅显式 `self.tell(...)`、`self.ask(...)` 或 `self.send_after(...)` 可以投递（将 `self` 赋给局部变量或向同类型其他实例投递均需 `pub on`）。使用 `pub on` 允许其他 Actor 实例投递消息。系统处理器（`on reply`、`on down`）禁止加 `pub`。`pub on` 不会自动开放外部 RPC，详见 [HTTP 与 TCP 服务](../applications/serve.md)。

同一发送方到同一接收方的消息按 FIFO 排列。成功入队并不保证已执行，需要结果时使用 [ask](ask.md)。
