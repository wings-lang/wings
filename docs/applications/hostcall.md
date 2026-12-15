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

Blocking operations belong on the asynchronous driver pool, never inline on an actor worker. Actors submit jobs with `hostcall_async(capability, payload, timeout_ms, then: handler)` (`EFFECT_ASYNC_HOSTCALL`), which returns a `req` capability immediately and never suspends the caller longer than the submission itself:

```wings
actor Agent {
  state pending: req? = null

  on ask(text: str) {
    pending = hostcall_async("io.http", text.bytes(), 30_000, then: io_done)
  }

  on reply io_done(id: req, res: Reply<bytes>) {
    match res {
      Reply::Ok(body) => { /* response bytes */ },
      Reply::Timeout => { /* the request exceeded timeout_ms */ },
      Reply::Cancelled => { /* id.cancel() fired first */ },
      _ => { /* driver rejection, panic, or quota failure */ }
    }
  }
}
```

The `then:` handler must be a context-free `on reply` completion handler `(id: req, res: Reply<bytes>)`; response bytes arrive as the `Ok` payload and correlations use `id`, the same `req` value returned by the submission. Timeout and cancellation share the request-table machinery with `.ask`: hub maintenance expires the request at `timeout_ms` even when the native job is still running, and `id.cancel()` completes it as `Reply::Cancelled` immediately. In both cases the driver's late completion is discarded, so every accepted submission delivers exactly one completion. The native job itself is not interruptible: cooperative capabilities observe the actor's cancellation token and deadline through their `HostcallContext`, and a capability that never returns leaks its request slot just like an unresponsive `.ask` target. Because asynchronous completions carry no context arguments, completion handlers with extra context parameters are rejected.

Rust hosts register implementations with `handle.register_async_capability(...)` and can submit jobs directly through `handle.submit_async_io(pid, callback, capability, payload, timeout, max_steps)`, which returns the encoded request capability. Registered capabilities are still per-actor grants: an actor calling an unregistered or ungranted capability faults with `HostcallRejected` at the submission boundary and no completion is delivered.

## The built-in `io.http` capability

`io.http` is a bounded plain-HTTP/1.1 client registered on the driver pool by the CLI when `--host-io io.http` is passed to `serve` (the same flag grants it scheduler-wide; actors spawned before the grant keep their frozen copy). Rust hosts can wire it manually with `register_async_capability(Arc::new(HttpIoCapability))` plus a grant. Payload and response are canonical-shaped JSON text:

- payload: `{"method": "POST", "url": "http://host/path", "body": "..."}` — `method` (one of `GET`/`POST`/`PUT`/`PATCH`/`DELETE`/`HEAD`) and `body` are optional and default to `GET` and empty; `url` is limited to 2,048 bytes and the body to 48 KiB.
- response: `{"status": 200, "body": "..."}` — the body is a JSON string; decode a JSON document body with a nested `json::parse` of that string.

The implementation is deliberately strict: only the `http` scheme (TLS is a deferred boundary — place the service on loopback or behind a terminating proxy), no redirects, no connection reuse, no custom headers, and response bodies must be valid UTF-8 within 48 KiB. `Connection: close` is always sent, so length-less responses are read to end-of-stream. Every stage checks the request's deadline and cancellation between 20 ms socket slices, matching the cooperative rules in the previous section.

The [AI agent sessions](../examples/agent.md) example shows end-to-end usage.

