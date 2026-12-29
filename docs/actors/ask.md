---
order: 4
---

# Requests and replies with ask

`ask` returns a request handle. While the worker processes the message, the sender can handle other messages.

A failed ordinary `ask` submission fails the handler. Use `try_ask` to handle refusal: only `Submit::Ok(req)` schedules a completion callback. A later timeout or cancellation does not undo an already delivered write.

Match `Submit` before recording a pending request. In the [submission example](../../examples/try-submit.wings), `let _ =` deliberately ignores a best-effort stop. Do not ignore admission when a later callback must release a slot. The [Agent](../examples/agent.md) keeps journal transitions separate from I/O: it selects one append action and maps a failed acknowledgement to `unavailable`. A rejected Rooms join instead returns `full` without changing the roster. These errors require different recovery decisions; there is no implicit conversion or blanket warning for explicitly discarded results.

Return the `ReplyTo<T>` from `defer_reply()` to answer later. Reject overlapping requests or track a bounded set by request ID. A `true` from `handle.reply(value)` means the handle was consumed, not that the caller received the value. Repeated, stale or expired and reclaimed handles return `false`. Normal holder exit, a crash or handler failure after deferral resolves outstanding requests as `Failed` unless timeout or cancellation already won. Each handle reserves request and byte quota against the holder and counts toward the scheduler's deferred limit (its request capacity).

## Submit a request

`on msg(args...) -> ReplyType { ... }` (including `-> ()`) handles request-reply calls, with `on msg -> T => expr` shorthand for single-expression handlers.

```wings
worker.ask(step(cmd), timeout: 500ms, then: on_step_done);
```

## Handle all outcomes

Use `then { ... }` to match `Reply<T>` without naming the request ID. The compiler infers `T` from the target and checks exhaustiveness. The block runs in a separate handler and sees the actor state at delivery, not the caller's locals. Bind the `ask` result to retain a cancellation handle. Use `then:` instead when you need the request ID or explicit context.

Outcome boundaries:
- Target already dead at submission: `try_ask` returns a rejection and ordinary `ask` fails the handler at the call site; no completion callback runs.
- Admitted request whose target exits before starting the handler: delivers `Reply::Dead`.
- Target handler fails during execution: delivers `Reply::Failed`.
- Holder exits or fails after taking a `defer_reply()` handle: delivers `Reply::Failed`.
- Once `Reply::Ok`, `Reply::Timeout`, or `Reply::Cancelled` wins, that terminal outcome is preserved with no second callback.

```wings
let pending = worker.ask(step(cmd), timeout: 500ms) then {
  Reply::Ok(text) => { last_reply = text }
  Reply::Timeout => { last_reply = "timeout" }
  Reply::Cancelled => { last_reply = "cancelled" }
  Reply::Dead => { last_reply = "target exited" }
  Reply::Failed(_) => { last_reply = "execution failed" }
}
```

An explicitly named handler expresses the same outcomes:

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

## Limit outstanding requests per target

`examples/ask-window.wings` keeps one `ask_window(initial, ceiling)` per worker. Before sending, call `try_admit(window, remaining, service)` with the remaining deadline and estimated service time in milliseconds. It returns `null` when the window is full or the budget cannot cover the pending requests plus this one. Only commit the returned window after submitting the request.

Call `finish_ask(window, success)` once per completion. A full window of successful replies increases the limit by one up to the ceiling. A timeout or other unsuccessful reply halves it, with a floor of one. This is an optional Wings policy, not a scheduler limit. Timed-out work can still run at the target.

[Timeouts and cancellation](cancellation.md)
