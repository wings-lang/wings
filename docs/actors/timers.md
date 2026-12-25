---
order: 6
---

# Timers

`target.send_after(delay_ms, msg(args...))` (or `self.send_after(...)` for self-timers) schedules a delayed one-way message and returns a `timer`. `handle.cancel()` returns `true` only when it cancels the timer.

## Schedule one tick

```wings
actor Clock {
  state ticks = 0
  on start { self.send_after(10ms, tick) }
  on tick { ticks += 1 }
  on read -> int => ticks
}
```

Each `start` schedules one message. To repeat, schedule the next tick from the handler and stop rescheduling on shutdown. The delay does not guarantee an execution deadline.

[Capacity limits](../applications/limits.md)
