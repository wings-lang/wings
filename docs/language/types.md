---
order: 2
---

# Data types

Wings checks message signatures and value types before generating native code.

## Scalars and text

| Type | Description | Bounds & Semantics |
|---|---|---|
| `int` | 64-bit signed integer (`i64`) | Checked add/sub/mul/neg/div/rem; bitwise `&`, `\|`, `^`, `<<`, `>>` (shifts require `0..64`, `>>` is arithmetic/sign-extending); overflow, division by zero, or out-of-range shift triggers a managed fault |
| `bool` | Boolean `true` / `false` | Supports `!`, short-circuit `&&` / `\|\|`, and `==` / `!=` |
| `()` | Unit value `()` | Result type of one-way handlers and unit expressions |
| `str` | Immutable UTF-8 string | `0..=64 KiB` per value; supports escapes, `f"..."` interpolation, `+`, equality, and Unicode scalar `.len()` / `.at(i)` / `.slice(start, len)` |

## Constants and aliases

Top-level `[pub] const NAME [: T] = expr` evaluates compile-time `int`, `bool`, and duration expressions (rejecting cycles, overflow, division by zero, and out-of-range shifts). Top-level `[pub] type Alias = Target` defines a transparent alias that expands recursively for all storability, transferability, and map-key checks. Both follow `pub` / `import` module visibility rules.

```wings
pub type SessionId = int
pub const TIMEOUT = 500ms
```

`10ms`, `2s`, `1m`, and `1h` are checked `int` constants in milliseconds. They can be used wherever an `int` is expected, including timer and request timeouts.

[Collections and bytes](collections.md)
