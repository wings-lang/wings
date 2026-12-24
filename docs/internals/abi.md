---
order: 8
---

# Managed C ABI

- Generated native handlers receive a fixed-layout `*mut ScalarContext` containing a unified atomic safepoint control word (`CONTROL_CANCELLED | CONTROL_YIELD_REQUESTED`), remaining total steps, remaining time-slice steps, native stack limit pointer, active shrink-wrapped `ShadowFrame` list head, slow-path callbacks, heap callbacks, async effect hooks, and the managed fault-frame ring.
- Arithmetic overflow, division by zero, out-of-bounds slicing, step/stack exhaustion, and cancellation propagate strictly via status codes—**panicking or unwinding across the C ABI is strictly forbidden**.

## Artifact compatibility

Managed ABI `50` appends `FaultStack` (`depth` plus 32 frame ids) to `ScalarContext`. Manifests list non-inlined functions with declaration lines; `FaultReport.call_stack` maps retained frame ids to names and lines. Rebuild applications and their runtime together.

Managed ABI `48` adds `HEAP_JSON_SCALAR` (68). Argument and output point to the same three 64-bit words: conversion opcode (`as_int`, `as_float` or `as_bool`), document reference and key reference (zero for a direct conversion). On success the first two words hold flags and scalar bits. Flags distinguish a missing key (0), a present value of the wrong type (1) and a converted value (3). Rebuild applications and their runtime together.

`HeapCall` dispatches standard library operations at `0x100 + Runtime` with three scratch words (receiver and up to two arguments). For nullable results, the last word identifies the result schema, including `bytes?` for decoders. The runtime checks the input and owns result allocation.

`PackBytes` and `PackObject` use one count followed by up to 16 pairs of 64-bit words. The pairs carry a segment tag and value, or a key and JSON value. `JsonExtend` uses a count followed by up to 16 references including the original array. The compiler keeps reference operands live across the call.

> **Early Evolution Policy**: During `0.0.x`, the managed ABI, IR instruction set, artifact schemas, and crate interfaces carry no legacy compatibility shims; protocol changes update the implementation directly and require recompiling artifacts. `SCALAR_ABI_VERSION` currently serves only as an internal binary-layout mismatch guard between compiled artifacts and `wings-runtime`—formal ABI stabilization and resetting the ABI version to `v1` will be handled in `0.1.0`.

[Compilation and loading](aot.md)
