---
order: 7
---

# Lifecycle and monitor

`target.monitor(on_down_handler)` returns `()`, watches a target actor, and delivers `on down on_down_handler(dead: pid<TargetActor>, reason: ExitReason)` once if the target has already exited or terminates later. Both `on reply` and `on down` are system-only callbacks and cannot be targeted by `.tell`, `.ask`, `.send_after`, or host calls.

## Handle termination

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
