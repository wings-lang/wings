---
order: 6
---

# Pattern matching

`match value { pattern => expr, ... }` supports integer, boolean and string literals (float literals are rejected — match on `float` uses bindings or `_` with boolean guards), integer range patterns (`a..b`, `a..=b`, `..b`, `..=b`, `a..`, accepting negative literals and `UPPER_SNAKE_CASE` `int` constants; empty or fully covered ranges are rejected), `UPPER_SNAKE_CASE` integer/boolean constants, recursive tuple `(p1, p2)` and struct `Point { x, y: 0, .. }` patterns, nested `enum` variant destructuring (`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`), nullable `T?` (`null` / binding), recursive list patterns (`[]`, `[a, b, ..rest]`, `[a]`), or-patterns (`A(x) | B(x)`), pure boolean guards (`pat if cond => ...`), and `_` as a fallback. In patterns, `_` ignores a value, `snake_case` introduces a binding, and `UPPER_SNAKE_CASE` (ASCII uppercase letters, digits, `_`, with at least one letter) always resolves to a visible `int` or `bool` constant (unknown names error instead of binding; `float` constants are rejected). Bare `PascalCase` or mixed-case identifiers such as `Text` or `frameId` are rejected so a missing `Enum::` qualifier never silently binds a variable. Constants participate by value in exhaustiveness and unreachability checks, including across `import ... as` aliases (which preserve `UPPER_SNAKE_CASE` for constants). A match must cover every input without relying on guarded arms; `bool`, `int` (via full range partitions), `tuple`, `struct`, `enum` (including variant-aggregated nested patterns), `T?`, and list matches can do so without `_`, and missing-case diagnostics report a concrete unmatched pattern such as `(Phase::Ready, Event::Open)`. Unreachable arms are rejected. `if let <pattern> = expr { ... }` accepts any pattern (including `T?`, enums, lists, and or-patterns), and `opt ?? fallback` short-circuits when `opt` is non-null.

## Match a byte frame

```wings
fn read_id(frame: bytes) -> int {
  let <<4:u8, id:i64be, _:bytes>> = frame else { return -1 }
  id
}

fn route(raw: bytes) -> bytes? {
  match raw {
    <<b"GET /events ", rest:bytes>> => rest
    _ => null
  }
}

fn decode_body(buf: bytes) -> bytes? {
  let <<len:u32be, _:u8, body:bytes(len), _:bytes>> = buf else { return null }
  body
}
```

Every integer segment requires an explicit width: `u8`, `u16be`, `u16le`, `u32be`, `u32le`, or `i64be`. An `UPPER_SNAKE_CASE` `int` constant segment such as `VERSION:u8` matches that constant value and is range-checked at compile time. A protocol enum segment such as `op:Opcode` reads using the enum's declared wire representation without repeating the width; unknown wire values fail the pattern match (taking `else` or the next arm) without faulting. A fixed byte literal `b"..."` matches exact bytes without a `:bytes` suffix. `:bytes(n)` reads `n` bytes where `n` is a non-negative integer constant or an integer bound earlier in the same pattern; negative or out-of-range lengths fail to match without pre-allocating. An unsized `:bytes` segment may only appear at the end to capture the remaining bytes (including an empty tail); without it, the frame length must match exactly. In `match`, include a fallback arm.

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
