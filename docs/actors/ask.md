---
order: 4
---

# Requests and replies with ask

`ask` returns a request handle. While the worker processes the message, the sender can handle other messages.

## Submit a request

`on msg(args...) -> ReplyType { ... }` (including `-> ()`) handles request-reply calls, with `on msg -> T => expr` shorthand for single-expression handlers.

```wings
worker.ask(step(cmd), timeout: 500ms, then: on_step_done);
```

## Handle all outcomes

```wings
on reply on_step_done(id: req, res: Reply<str>) {
  match res {
    Reply::Ok(text) => {
      turns += 1
      last_reply = text
    }
    Reply::Timeout => { last_reply = "err:timeout" }
    Reply::Cancelled => { last_reply = "err:cancelled" }
    Reply::Dead => { last_reply = "err:dead" }
    Reply::Failed(_) => { last_reply = "err:failed" }
  }
}
```

## Pass context to the callback

An inline `then:` block becomes a separate `on reply` handler. The first parameter is the request ID and the last is the reply. Parameters between them capture same-named values at submission. The caller keeps running; the callback reads actor state when its message runs. `hostcall_async` uses the same syntax with `Reply<bytes>`.

```wings
let pending = worker.ask(step(cmd), timeout: 500ms, then: |id: req, session: int, res: Reply<str>| {
  if let Reply::Ok(text) = res { last_reply = text }
})
```

Use `then: step_done(cmd.session_id)` to capture an ID at submission time. The callback receives `(id: req, session_id: int, res: Reply<str>)`. See the [full example](../examples/session-single-inflight.md).

> A rejected submission, for example a full target mailbox, fails at the call site. No completion callback runs. A timeout does not retract a message.

[Timeouts and cancellation](cancellation.md)
