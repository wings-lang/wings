---
order: 5
---

# Host capabilities

Actors invoke explicitly granted host capabilities via `hostcall(capability, payload, timeout_ms) -> bytes` (`EFFECT_HOSTCALL`). The runtime checks payload and response limits and returns managed `bytes` on the caller's `AotHeap`. Native callbacks (including `clock.now_ms`) run inline on an actor worker outside the scheduler lock. Register only bounded, nonblocking callbacks; blocking I/O would stall other actors on that worker. Deadline and cancellation checks before and after invocation, and cooperative checks inside the callback, cannot interrupt native code or roll back host side effects. Use a separate service and asynchronous messages for operations that wait.

## Grant a capability

```rust
handle.grant_actor_capability(pid, "clock.now_ms")?;
```

```wings
on now -> int => hostcall("clock.now_ms", b"", 1000).i64_at(0)
```

The built-in clock returns eight big-endian bytes. Register custom capabilities with `register_host_capability` before granting them. `--trusted` alone does not grant a capability.

## Asynchronous I/O

Rust hosts can use `register_async_capability` and `submit_async_io` with an `(int, int, bytes)` message handler. Queue time can exceed the timeout.

> TODO: expose asynchronous capability calls in Wings and document delivery failure handling.
