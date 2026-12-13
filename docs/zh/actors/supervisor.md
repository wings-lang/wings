---
order: 8
---

# Supervisor 监督树

`supervisor` 为子节点命名，指定重启策略，并限制时间窗口内的重启次数。

```wings
actor Worker(seed: int) {
  state count = seed
  on read -> int => count
}

supervisor Pool {
  strategy: one_for_one
  max_restarts: 3
  within: 5s
  child primary: Worker(10) restart: permanent
}
```

## 选择策略

`one_for_one` 只重启出错的子节点，`one_for_all` 重启整组，`rest_for_one` 同时重启声明顺序中排在其后的节点。子节点策略有 `permanent`、`transient` 和 `temporary`。

## 重新获取引用

通过 `pool.ask(primary(), timeout: 1s, then: got_worker)` 查询 `pid<Worker>?`。重启会使旧 PID 失效，新实例从初始状态开始。滚动窗口内超过重启上限时，监督器终止，并通知监控方或上级监督器。
