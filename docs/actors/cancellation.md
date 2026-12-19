---
order: 5
---

# Timeouts and cancellation

| Type | Description | Bounds & Semantics |
|---|---|---|
| `req` / `req?` | Request capability | Returned by `.ask`, passed to `on reply` handlers, and supports idempotent `.cancel()`. Direct `state inflight: req? = null` is allowed for single-inflight tracking; `req` cannot be sent across actors or stored inside structs, enums, lists, or maps |

## Grouped requests

`examples/request-scope.wings` tracks two child requests with two `req?` slots. `begin` rejects overlapping groups and applies the same relative timeout separately to both calls. Failure cancels the sibling. Completion and cancellation clear handles so late replies with mismatched IDs are ignored. The worker has an independent lifetime. Admission still happens per call: rejection of the second submission cannot undo the first delivery. The example does not provide atomic batch submission or a global deadline.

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
