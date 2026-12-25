---
order: 7
---

# Lifecycle and monitor

`target.monitor(on_down_handler)` returns `mon` (cancel with `handle.demonitor() -> bool`), watches a target actor, and delivers `on down on_down_handler(dead: pid<TargetActor>, reason: ExitReason)` once if the target has already exited or terminates later. Both `on reply` and `on down` are system-only callbacks and cannot be targeted by `.tell`, `.ask`, `.send_after`, or host calls.

## Handle termination

In a handler without a reply, `self.stop()` ends the current actor immediately. No subsequent statements run. Monitors receive `ExitReason::Normal`, pending timers are released, and effects already sent are not rolled back. You cannot stop a peer with `other.stop()`. [Wings Rooms](../examples/rooms.md) uses this to retire idle rooms.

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

`ExitReason` variants are `Normal`, `Fault(str)`, `OutOfMemory`, `BudgetExceeded` and `Killed`. Compare the dead PID before clearing the active reference. A monitor reports termination; it does not restart the actor.

[Recovery example](../examples/restart.md)
