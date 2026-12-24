---
order: 5
---

# Known limits

`0.0.x` does not guarantee backward compatibility. Recompile trusted sources when changing versions.

## Application boundaries

- Maps are not comparable with `==`/`!=`, and map values cannot be nullable. Structs and actor state allow up to 16 fields, enum variants up to 15 payload fields, and tuples 2–16 elements. Cross-module templates require explicit type arguments. `protocol` checks record fields, not methods. Local closures, including capturing ones, can be passed as function values within an actor, but function values cannot be returned, stored or sent across actors, and a closure cannot capture a function value of its own signature. Actor-local `req` handles can be stored in lists and map values, but cannot be sent across actors or stored in structs, enums or tuples.
- A supervisor restarts an instance, not its data. The default HTTP health endpoint is not a readiness check.
- `hostcall` runs on a worker. Keep blocking I/O outside it.

## Measurement boundaries

Short CI runs do not replace dedicated bare-metal soaks. OS loader metadata is measured at process scope, not per tenant.

[Capacity](../applications/limits.md) · [Benchmarks](../benchmarks/method.md) · [Roadmap](../roadmap.md)
