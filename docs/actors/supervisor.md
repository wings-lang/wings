---
order: 8
---

# Supervision trees

A `supervisor` names children, sets a restart policy and limits repeated failures within a time window.

```wings
actor Worker(seed: int) {
  state count = seed
  on read -> int => count
}

supervisor Pool {
  strategy: one_for_one
  max_restarts: 3
  within: 5s
  child primary: Worker(10) restart: permanent
}
```

## Choose a policy

`one_for_one` replaces the affected child. `one_for_all` restarts the group. `rest_for_one` also restarts subsequent siblings in declaration order. Child policies are `permanent`, `transient` and `temporary`.

## Recover a reference

Query `pool.ask(primary(), timeout: 1s, then: got_worker)` for `pid<Worker>?`. A restart invalidates the previous PID and initializes fresh state. Exceeding the rolling limit terminates the supervisor and notifies its monitor or parent.
