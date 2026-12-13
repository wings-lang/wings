---
order: 7
---

# Structs and enums

| Type | Description | Bounds & Semantics |
|---|---|---|
| `struct` | Top-level shared or actor-local record | Nominal typing; up to 32 schemas per actor and 8 fields per schema; supports named literals and `Struct { field: v, ..base }` functional updates |
| `enum` | Algebraic data type (unit, tuple, named variants) | Nominal tagged union with exact GC root tracking; constructed via `Enum::Variant(...)` and destructured exhaustively with `match` |

## Update a record

```wings
struct Point { x: int, y: int }
fn move_x(point: Point, x: int) -> Point => Point { x, ..point }
```

`Point { x, y, ..base }` reads the in-scope `x` and `y` bindings and takes other fields from `base`.

## Model alternatives

```wings
enum WorkerState {
  Idle,
  Busy(started_at: int),
  Crashed(reason: ExitReason),
}
```

Reference fields are traced by variant. Use [pattern matching](patterns.md) to handle each state.
