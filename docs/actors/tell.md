---
order: 3
---

# Send a message with tell

`target.tell(msg(args...))` enqueues a non-blocking one-way message. The target must be a statically typed `pid<Actor>`: a bare `pid` carries no actor evidence, so `.tell`, `.ask` and `.send_after` on it are rejected at compile time rather than silently resolved against the current actor's handler table. Typed pids widen implicitly into bare `pid` bindings, but bare pids never narrow back into `pid<Actor>`.

## One-way handlers

```wings
actor Inbox {
  state total = 0
  on add(value: int) { total += value }
  on enqueue { self.tell(add(1)) }
}
```

`on msg(args...) { ... }` (without `->`) accepts one-way messages.

Delivery follows FIFO order from one sender to one receiver. Enqueueing does not confirm execution. Use [ask](ask.md) if you need the result.
