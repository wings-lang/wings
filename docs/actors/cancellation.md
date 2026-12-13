---
order: 5
---

# Timeouts and cancellation

| Type | Description | Bounds & Semantics |
|---|---|---|
| `req` / `req?` | Request capability | Returned by `.ask`, passed to `on reply` handlers, and supports idempotent `.cancel()`. Direct `state inflight: req? = null` is allowed for single-inflight tracking; `req` cannot be sent across actors or stored inside structs, enums, lists, or maps |

## Cancel a pending request

```wings
on cancel_inflight {
  let pending = inflight else { return }
  pending.cancel()
  inflight = null
  last_reply = "cancel_requested"
}
```

Cancellation, completion and timeout can race. Compare the callback ID with the current request before changing state. Clearing `inflight` lets the [manager](../examples/session-single-inflight.md) ignore late callbacks.

> Cancellation and timeout do not undo delivery. Use a separate business ID to deduplicate retries.
