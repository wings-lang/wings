---
order: 9
---

# Errors and effects

`fail()` and `fail("message")` have the diverging never type (`!`), so they can appear in any value-producing branch (`if`/`match` arms, `??` fallback). They raise a managed fault while leaving committed state and already-dispatched effects intact.

## Managed faults

Integer overflow, division by zero, slice bounds violations, step exhaustion, heap quota errors, and stack-limit faults trap into `ExecutionFault`, roll back uncommitted state mutations, record a `last_exit` diagnostic snapshot, and leave peer actors unaffected.

With the scheduler, a failed handler can retire the actor. Return a normal result for recoverable business conditions such as a full room.

## Effects that survive failure

`spawn`, `.tell`, `.ask`, `.send_after`, `.monitor`, and `hostcall` take effect and charge quotas immediately at the call site; if the handler subsequently faults, already-dispatched messages and spawned children are not rolled back (no cross-process distributed transactions). The compiler and `wings-lsp` emit warnings `W001` (side effect before explicit `fail()` on the same path; mutually exclusive branches do not warn), `W002` (silently discarded `Result`, suppress with `let _ = ...`), `W003` (discarded, overwritten, unused, or duplicate-replied local `ReplyTo<T>` handle), `W004` (overwritten local `req` handle), and `W005` (overwritten or post-cancel reused local `timer`/`monitor` handle). `wings check --deny-warnings` turns any warning into a nonzero exit status, `wings explain <code>` (`W001`–`W005`) prints the trigger and fix, and `wings check --effects` prints per-handler side-effect and error-path summaries (shared with `wings-lsp` hover).

> A restart creates a new actor. It does not restore a previous snapshot.
