---
order: 2
---

# 创建 Actor

`spawn TargetActor(args...)` 使用 `actor TargetActor(params...)` 声明的不可变构造参数创建子进程并返回 `pid<TargetActor>`。构造参数仅在 `state` 初始表达式作用域内可见；运行时在发布子 PID 前校验参数并预留配额，初始化失败则不发布 PID 且完整退账。自派生同样写当前 Actor 类型名（`spawn SelfActor(args...)`），`self` 指向当前进程，两者均为 `pid<SelfActor>` 类型化引用，可直接收发消息。

## 传入初始值

```wings
actor Worker(seed: int) {
  state count = seed
  on read -> int => count
}

actor Manager {
  state worker: pid<Worker>? = null
  on boot { worker = spawn Worker(7) }
}
```

只调用一次 `boot`。覆盖 PID 不会停止旧 Worker。自动管理重启可使用[监督树](supervisor.md)。
