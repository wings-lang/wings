---
order: 9
---

# Nullable types

| Type | Description | Bounds & Semantics |
|---|---|---|
| `T?` | Nullable optional value | Wraps any value type (including `pid<Actor>?`, `int?`, `str?`, structs, enums); accepts `null` and narrows via `if let x = opt`, `match`, or short-circuit `opt ?? fallback` |

## Choose a fallback

```wings
fn label(name: str?) -> str => name ?? "guest"
```

`??` evaluates its right operand only when the left is `null`. To leave a handler early, use `let target = worker else { return false }`. A non-null PID can still refer to an actor that has exited.

[PID lifetime](../actors/pid.md)
