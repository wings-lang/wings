---
order: 7
---

# Structs and enums

| Type | Description | Bounds & Semantics |
|---|---|---|
| `struct` | Top-level shared or actor-local record | Nominal typing; up to 32 schemas per actor and 16 fields per schema; supports named literals and `Struct { field: v, ..base }` functional updates |
| `enum` | Algebraic data type (unit, tuple, named variants) | Nominal tagged union with exact GC root tracking; constructed via `Enum::Variant(...)` and destructured exhaustively with `match` |

## Update a record

```wings
struct Point { x: int, y: int }
fn move_x(point: Point, x: int) -> Point => Point { x, ..point }
```

`Point { x, y, ..base }` reads the in-scope `x` and `y` bindings and takes other fields from `base`.

## Unpack tuples and records

```wings
fn locate(point: Point) -> (Point, str) => (point, "home")
fn coordinate(point: Point) -> int {
  let (position, label) = locate(point)
  let Point { x, y: offset } = position
  x + offset + label.len()
}
```

Tuples have 2 to 16 elements. Their types and order determine the tuple type. A tuple binding must match the full arity. A record binding can select fields by name and rename them with `:`. Each binding evaluates its right-hand side once.

## Model alternatives

```wings
enum WorkerState {
  Idle,
  Busy(started_at: int),
  Crashed(reason: ExitReason),
}
```

Reference fields are traced by variant. Use [pattern matching](patterns.md) to handle each state.

## Protocol enums

```wings
enum Opcode: u8 {
  Text = 1,
  Close = 8,
  Ping = 9,
}
```

A protocol enum declares an explicit wire representation (`u8`, `u16be`, `u16le`, `u32be`, `u32le`, or `i64be`). Every variant must be a unit variant with an explicit, unique integer value within the representation's range. Protocol enums do not implicitly convert to or from `int`; encode and decode them directly in byte frames (`<<b"WG", op:Opcode>>` / `let <<b"WG", op:Opcode>> = frame else { ... }`) or match them exhaustively with `match`.
