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

For keyed fan-out aggregation, `examples/standard/keyed_group.wings` layers `all_keyed` coordination on the same limits and handle helpers, and `examples/request-all-keyed.wings` demonstrates it. Submissions take a list of unique `int` keys and collect replies into `map<int, int>` by key regardless of arrival order; empty, duplicate-key and over-limit submissions are rejected before dispatch. `begin_all_keyed`, `next_keyed`, `on_keyed_reply`, `cancel_keyed` and `expire_keyed` mirror the group transitions and expose `keyed_value`, `keyed_results`, `keyed_failed_key`, `keyed_pending` and `keyed_inflight`. Replies from an older `group_id` generation are `Stale` even when a new group reuses the same keys. Cancellation and timeouts stay in handlers; the example spawns one worker per key so a failed handler cannot strand later dispatches to a retired target.

For `race`, `any`, and `all_settled` coordination over the same bounded limits, see `examples/standard/coordination.wings` (`CoordMode::Race`, `CoordMode::Any`, `CoordMode::AllSettled`), `examples/standard/protocol_tools.wings` (timeout budgets, exponential retry backoff, SSE formatting, and WebSocket frame header decoding), and `examples/test-coordination.wings`.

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
