---
order: 9
---

# Errors and effects

`fail()` and `fail("message")` have the diverging never type (`!`), so they can appear in any value-producing branch (`if`/`match` arms, `??` fallback). They raise a managed fault while leaving committed state and already-dispatched effects intact.

## Managed faults

Integer overflow, division by zero, slice bounds violations, step exhaustion, heap quota errors, and stack-limit faults trap into `ExecutionFault`, roll back uncommitted state mutations, record a `last_exit` diagnostic snapshot, and leave peer actors unaffected.

With the scheduler, a failed handler can retire the actor. Return a normal result for recoverable business conditions such as a full room.

## Effects that survive failure

`spawn`, `.tell`, `.ask`, `.send_after`, `.monitor`, and `hostcall` take effect and charge quotas immediately at the call site; if the handler subsequently faults, already-dispatched messages and spawned children are not rolled back (no cross-process distributed transactions). The compiler and `wings-lsp` emit a warning (`W001`) highlighting both the side-effect site and an explicit `fail()` on the same execution path (mutually exclusive branches do not warn), and `W002` when a `Result` return value is silently discarded (suppress with `let _ = ...`). `wings check --deny-warnings` turns either warning into a nonzero exit status, and `wings explain W001` or `wings explain W002` prints the trigger, minimal example and fix.

> A restart creates a new actor. It does not restore a previous snapshot.
