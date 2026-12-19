---
order: 6
---

# Pattern matching

`match value { pattern => expr, ... }` supports integer, boolean and string literals (float literals are rejected — match on `float` uses bindings or `_` with boolean guards), nested `enum` variant destructuring (`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`), nullable `T?` (`null` / binding), recursive list patterns (`[]`, `[a, b, ..rest]`, `[a]`), or-patterns (`A(x) | B(x)`), pure boolean guards (`pat if cond => ...`), and `_` as a fallback. A match must cover every input without relying on guarded arms; `bool`, `enum` (including variant-aggregated nested patterns), `T?`, and list matches can do so without `_`. Unreachable arms are rejected. `if let <pattern> = expr { ... }` accepts any pattern (including `T?`, enums, lists, and or-patterns), and `opt ?? fallback` short-circuits when `opt` is non-null.

## Match a byte frame

```wings
fn read_id(frame: bytes) -> int {
  let <<4, id:i64be, _:bytes>> = frame else { return -1 }
  id
}
```

The first byte must be `4`. A short frame or a different tag takes the `else` branch. Without a final `:bytes` segment, the length must match exactly. A trailing `:bytes` captures the remaining bytes, including an empty buffer. In `match`, include a fallback arm.

## Match a list

```wings
fn first_or_zero(values: [int]) -> int {
  match values {
    [first, .._] => first
    [] => 0
  }
}
```

The empty case makes this exhaustive. For an enum, cover each variant or add a final wildcard.

[Structs and enums](records.md)
