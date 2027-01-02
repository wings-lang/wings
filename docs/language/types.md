---
order: 2
---

# Data types

Wings checks message signatures and value types before generating native code.

## Scalars and text

| Type | Description | Bounds & Semantics |
|---|---|---|
| `int` | 64-bit signed integer (`i64`) | Checked add/sub/mul/neg/div/rem; bitwise `&`, `\|`, `^`, `<<`, `>>` (shifts require `0..64`, `>>` is arithmetic/sign-extending); overflow, division by zero, or out-of-range shift triggers a managed fault |
| `duration` | Static millisecond duration (backed by `i64`) | Literals `10ms`, `2s`, `1m`, `1h` with compile-time overflow checks; supports `+`, `-`, `==`, `!=`, `<`, `<=`, `>`, `>=` on `duration`; convert explicitly with `duration::from_ms(ms)`, `duration::from_secs(s)`, and `d.as_ms()`; required by `ask(timeout:)`, `send_after`, `hostcall`, `hostcall_async`, and supervisor `within:` |
| `size` | Static byte capacity (backed by `i64`) | Literals `64KiB` (`65,536` bytes), `16MiB` (`16,777,216` bytes) with compile-time overflow checks; supports `+`, `-`, `==`, `!=`, `<`, `<=`, `>`, `>=` on `size`; convert explicitly with `size::from_bytes(n)` and `s.as_bytes()`; mixing with `duration` or `int` is a compile-time type error |
| `float` | 64-bit IEEE-754 float (`f64`) | `+`, `-`, `*`, `/` and comparisons follow IEEE semantics (division by zero yields an infinity or `NaN` for `0.0 / 0.0`, never a fault; `NaN != NaN` is `true`, `NaN == NaN` and ordered comparisons with `NaN` are `false`, and `-0.0 == 0.0`); `%` and bitwise operators are unsupported; `float` cannot be used as a `map` key; literals like `1.5`, `2e3` (a fraction needs digits after the dot, an exponent needs digits); mixing with `int` is a type error — convert explicitly with `i.to_float()` / `f.to_int()` (the latter faults on NaN, infinities, or out-of-range values); `float` literals and `UPPER_SNAKE_CASE` float constants are valid match patterns using IEEE equality (matches still need a fallback arm) |
| `bool` | Boolean `true` / `false` | Supports `!`, short-circuit `&&` / `\|\|`, and `==` / `!=` |
| `()` | Unit value `()` | Result type of one-way handlers and unit expressions |
| `str` | Immutable UTF-8 string | `0..=64 KiB` per value; supports escapes, `f"..."` interpolation, `+`, equality, Unicode scalar `.len()` / `.at(i)`, `.byte_len()` (UTF-8 byte count without copying), and half-open range slicing `s[start..end]` / `s[..end]` / `s[start..]` (`0 <= start <= end <= len`, O(n) scalar scan) |
| `json` | Immutable canonical JSON document | See [JSON documents](json.md) |

`text.trim()` removes Unicode whitespace at both ends. `trim_start()` removes it only at the start and `trim_end()` only at the end. All three preserve internal whitespace and return `""` for empty or whitespace-only input. For example, `"  A B\n".trim_start()` returns `"A B\n"`.

`text.strip_prefix(prefix)` and `text.strip_suffix(suffix)` return `str?`. They remove exactly one matching prefix or suffix, without case conversion or normalization. `"abab".strip_prefix("ab")` returns `"ab"`. A mismatch returns `null`, an empty pattern returns the original string, and a full match returns `""`.

`text.contains(part)`, `text.starts_with(prefix)`, `text.ends_with(suffix)`, and `text.index_of(part)` are case-sensitive without Unicode normalization. Empty patterns match (`starts_with("")` / `ends_with("")` / `contains("")` return `true`; `index_of("")` returns `0`). `text.index_of(part)` returns the zero-based Unicode scalar index of the first match (matching `s[start..end]` indexing) or `null` when absent. `text.split(separator)` and `text.replace(part, replacement)` match exact UTF-8 sequences left to right without overlap or Unicode normalization. Splitting preserves empty fields: `",a,,".split(",")` returns `["", "a", "", ""]`. An empty replacement deletes matches. An empty separator or search pattern for these two operations, more than 1,024 fields, or a string result over 65,536 bytes fails the handler. `text.to_lowercase()` and `text.to_uppercase()` map individual Unicode scalars without locale or contextual rules; one scalar may expand into several (for example `ß` to `SS`, `İ` to `i` + `U+0307`, and `ΟΣ` to `οσ`), and expanding over 65,536 bytes fails the handler. See [the standard library example](../../examples/stdlib.wings).

`int::parse(text)` and `float::parse(text)` return `int?` and `float?`. They accept signed decimal text, including a fractional part or exponent for floats. Empty input, whitespace, separators, more than 1,024 UTF-8 bytes, overflow and non-finite values return `null`. Floating-point underflow can round to zero. Use `text.trim()` explicitly for padded inputs. `.to_str()` formats a number without locale-dependent separators.

`value.abs()`, `value.min(other)`, `value.max(other)` and `value.clamp(low, high)` require operands of the same numeric type. Clamping includes both bounds; equal bounds are valid. Reversed bounds, any non-finite operand or taking the absolute value of the minimum integer fail the handler. Min and max retain the receiver on ties, including signed zero. On `float`, `value.is_finite()` returns `true` for finite numbers (including both signed zeros) and `false` for NaN and infinities; `value.floor()`, `value.ceil()`, and `value.round()` round finite floats (rejecting NaN/infinities with a managed fault, with `round` rounding half-way cases away from zero), and `value.sqrt()` returns `float?` (`null` on negative or non-finite inputs).

`int::parse_radix(text, base)` accepts an optional `+` or `-` followed by ASCII digits in base 2 through 36. Letters are case-insensitive. `int::parse_radix("-2A", 16)` returns `-42`. Invalid bases, missing or invalid digits, prefixes such as `0x` in hexadecimal, whitespace, separators, inputs over 1,024 bytes and signed 64-bit overflow return `null`.

Use `value.checked_add(other)` or `value.checked_mul(other)` when integer overflow is an expected input error. These return `int?`: the exact result on success and `null` on overflow. Ordinary `+` and `*` still fail the handler on integer overflow.

## Constants, aliases and opaque types

Top-level `[pub] const NAME [: T] = expr` evaluates compile-time `int`, `duration`, `size`, `float`, and `bool` expressions (rejecting cycles, overflow, division by zero, and out-of-range shifts). Top-level `[pub] type Alias = Target` defines a transparent alias that expands recursively for all storability, transferability, and map-key checks.

Top-level `[pub] opaque type ConnId = int` (or `= str`) defines a nominal wrapper with zero runtime allocation (`opaque` is a contextual keyword recognized only before `type`). Opaque types are never implicitly interchangeable with their underlying type or with each other, even inside the defining module. Only the defining module may construct values with `ConnId(raw)` or unwrap them with `id.raw()`; external modules must go through exported functions. Opaque types support `==` / `!=` on the same type, `map` keys, `struct` / `enum` fields, and cross-actor messages/replies, while disallowing direct arithmetic, string concatenation, and automatic `json::decode` / `json::encode`. Different modules' same-name opaque types are distinct, while `import ... as` aliases refer to the same type.

```wings
pub type Timeout = duration
pub opaque type ConnId = int
pub const TIMEOUT: duration = 500ms
pub const BUFFER_CAP: size = 64KiB
```

`10ms`, `2s`, `1m`, and `1h` have static type `duration`; `64KiB` and `16MiB` have static type `size`. Both are represented as 64-bit integers at runtime with zero wrapper overhead, while preventing unit mix-ups such as `500ms + 64KiB` or passing a `size` or bare `int` to a timeout parameter.

[Collections and bytes](collections.md)
