---
order: 5
---

# Timeouts and cancellation

| Type | Description | Bounds & Semantics |
|---|---|---|
| `req` / `req?` | Request capability | Returned by `.ask`, passed to `on reply` handlers, and supports idempotent `.cancel()`. Direct `state inflight: req? = null` is allowed for single-inflight tracking. Actor-local handles can also be stored in lists and map values, including state fields such as `state pending: map<int, req> = #{}`; `req` cannot be sent across actors or stored inside structs, enums or tuples |

## Grouped requests

`examples/request-scope.wings` tracks two child requests with two `req?` slots. `begin` rejects overlapping groups and applies the same relative timeout separately to both calls. Failure cancels the sibling. Completion and cancellation clear handles so late replies with mismatched IDs are ignored. The worker has an independent lifetime. Admission still happens per call: rejection of the second submission cannot undo the first delivery. The example does not provide atomic batch submission or a global deadline.

For reusable bounded `all` coordination with concurrency and pending caps, see `examples/standard/request_group.wings` and `examples/request-group.wings`. The library tracks a monotonic `group_id`, distinguishes rejected submissions (`RejectedBusy` / `RejectedFull` / `RejectedInvalid`) from failed replies, resolves cancel-vs-completion races, and marks late replies as `Stale` without blocking the actor. `empty_handles`, `track_handle`, `release_handle` and `handle_count` manage a `map<int, req>` keyed by slot, so handlers can actively cancel every remaining sibling handle on early failure, explicit cancellation or group deadline. `examples/request-handles.wings` demonstrates the same dynamic handle map and list directly; cancellation is an effect and therefore stays in handlers rather than in library functions. Retry, backoff, and business deduplication remain in application or package code.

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
