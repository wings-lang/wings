---
order: 5
---

# Known limits

`0.0.x` does not guarantee backward compatibility. Recompile trusted sources when changing versions.

## Language limits

| Feature | Current limit |
|---|---|
| [Records](../language/records.md) and [state](../language/state.md) | Up to 32 fields per struct or actor, 31 payload fields per enum variant and 2–16 tuple elements. |
| [Generics](../language/functions.md) | Up to 16 type parameters per template, 96 instances per file and 384 per import graph. Cross-module templates require explicit type arguments. `protocol` checks fields, not methods. |
| [Function values](../language/functions.md) | Local closures can capture values and be passed within one actor. A closure cannot capture a function value of its own signature. Functions cannot return function values, and actors cannot store or send them. |
| [Error propagation](../language/functions.md) | For `Result<T, E>`, `?` requires the same error type `E` in the enclosing return type. Use `match` to convert errors explicitly. |
| [Maps](../language/collections.md) | Values cannot be nullable. Maps do not support `==` or `!=` and do not guarantee iteration order. |
| [Request handles](../actors/cancellation.md) | `req` can appear in actor-local lists and map values, but not in structs, enums, tuples or cross-actor transfers. |
| [Service contracts](../actors/pid.md) | `pid<Service>` supports constructor injection, actor state, constructor forwarding, nullable `pid<Service>?`, actor-local `struct` fields, `map<K, pid<Service>>` values, and `.tell`/`.ask` on contract messages. Comparing two `pid<Service>` values with `==`/`!=`, map keys, lists/tuples/enums, and cross-actor message parameter/reply transfer are not supported yet. |

## Application boundaries

- A supervisor restarts an instance, not its data. The default HTTP health endpoint is not a readiness check.
- `hostcall` runs on a worker. Keep blocking I/O outside it.

## Measurement boundaries

Short CI runs do not replace dedicated bare-metal soaks. OS loader metadata is measured at process scope, not per tenant.

[Capacity](../applications/limits.md) · [Benchmarks](../benchmarks/method.md) · [Roadmap](../roadmap.md)
