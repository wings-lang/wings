---
order: 7
---

# 生命周期与 Monitor

`target.monitor(on_down_handler)` 返回 `mon`，可用 `handle.demonitor() -> bool` 取消，监控目标 Actor 生命周期；若目标已退出或后续异常/正常终止，向当前 Actor 投递一次 `on down on_down_handler(dead: pid<TargetActor>, reason: ExitReason)` 通知。`on reply` 与 `on down` 均属系统回调，不能作为 `.tell`、`.ask`、`.send_after` 或宿主投递的目标。

## 处理退出

在无回复的 handler 中，`self.stop()` 会立即结束当前 Actor，后续语句不再执行。监控方收到 `ExitReason::Normal`，待触发的定时器被释放，已发出的副作用不回滚。不能用 `other.stop()` 结束其他 Actor。[Wings Rooms](../examples/rooms.md) 用它回收空闲房间。

```wings
on down worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
  let current = worker else { return }
  if dead != current { return }
  worker = null
  inflight = null
  if let ExitReason::Normal = reason { return }
  last_reply = "err:worker_down"
}
```

`ExitReason` 包含 `Normal`、`Fault(str)`、`OutOfMemory`、`BudgetExceeded`、`Killed`。清理当前引用前先核对退出的 PID。监控只报告退出，不会自动重启 Actor。

[恢复示例](../examples/restart.md)
