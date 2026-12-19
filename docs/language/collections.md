---
order: 8
---

# Lists, maps and bytes

Updates return new values. Bind the result or assign it to a mutable local or state field.

## Lists and maps

`[for value in [1, 2, 3] if value > 1 => value * 2: int]` produces `[4, 6]`. The filter is optional. Specify the output element type after `:`. The input is evaluated once. Mapping runs in order and uses a temporary reversed list before restoring the output order.

| Type | Description | Bounds & Semantics |
|---|---|---|
| `[T]` | Immutable persistent list | Supports `[a, b, ..tail]`, `.is_empty()`, and recursive list pattern destructuring (`[]`, `[a, b, ..rest]`) for scalars, `str`, `bytes`, `struct`, `enum`, `T?`, and nested `[[T]]` with exact GC tracing; crosses actor message, reply, and `spawn` boundaries recursively (bounded to 1,024 nodes, depth 16, 64 KiB bytes; `[int]` uses a fast scalar payload up to 64 elements) |
| `map<K, V>` | Actor-local immutable persistent map | Bounded to 1,024 entries / 64 KiB; keys are `int`, `str`, or `pid`/`pid<A>`, values cannot be nullable or contain `req`; supports `#{ k: v }`, `.len()`, `.contains(k)`, `.get(k) -> V?`, `.set(k, v)`, `.remove(k)`, and snapshot `for (k, v) in m`; actor-local only (not cross-actor serializable, not comparable with `==`/`!=`) |

`[value, ..xs]` creates a new list with `value` at the front and `xs` as its shared tail. If `xs` is `[1, 2]`, then `let ys = [3, ..xs]` gives `ys` the value `[3, 1, 2]` and leaves `xs` unchanged. If you declared `xs` with `var`, use `xs = [3, ..xs]` to rebind it to the new list.

```wings
actor Visits {
  state counts: map<int, int> = #{}
  on visit(id: int) -> int {
    let next = (counts.get(id) ?? 0) + 1
    counts = counts.set(id, next)
    next
  }
}
```

## Byte buffers

| Type | Description | Bounds & Semantics |
|---|---|---|
| `bytes` | Immutable byte buffer | `0..=64 KiB` per value; supports `b"..."`, `bytes::fill(len, byte)`, `.len()`, `.at(i)`, `.set(i, byte)`, `.slice(start, len)`, `bytes + bytes`, and big-endian `.i64_at(offset)` / `.set_i64(offset, value)` |

`bytes::fill(8, 0).set_i64(0, 42).i64_at(0)` yields `42`.

`let frame = <<4, id:i64be, payload:bytes>>` builds one buffer from at most 16 segments. Each segment defaults to `u8` (an `int` in `0..=255`); `i64be` writes a signed integer in eight bytes and `bytes` copies a buffer. The 64 KiB limit applies to the entire frame. Use `for byte in frame` to read integers in order, or [match a frame](patterns.md) to decode fields.
