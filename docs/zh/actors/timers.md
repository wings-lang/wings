---
order: 6
---

# 定时器

`target.send_after(delay_ms, msg(args...))` 调度延时单向消息，返回 `timer`。`handle.cancel()` 仅在成功取消时返回 `true`；给自己发延时消息显式写 `self.send_after(delay_ms, msg(args...))`。

## 调度一次心跳

```wings
actor Clock {
  state ticks = 0
  on start { self.send_after(10ms, tick) }
  on tick { ticks += 1 }
  on read -> int => ticks
}
```

每次 `start` 只安排一条消息。周期心跳需在处理器内再次调度，并在停机时停止续订。延时不保证执行截止时间。

[容量限制](../applications/limits.md)
