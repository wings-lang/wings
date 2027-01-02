---
order: 8
---

# Lists, maps and bytes

Updates return new values. Bind the result or assign it to a mutable local or state field.

## Lists and maps

`[for value in [1, 2, 3] if value > 1 => value * 2]` produces `[4, 6]`. The filter is optional and also supports conditional binding chains such as `[for user in users if let score = user.score && score >= 60 => score]`. The output element type is inferred from the result expression or the surrounding binding annotation (`let result: [int] = ...`). The input is evaluated once. Mapping runs in order and uses a temporary reversed list before restoring the output order.

| Type | Description | Bounds & Semantics |
|---|---|---|
| `[T]` | Immutable persistent list | Supports `[a, b, ..tail]`, `.is_empty()`, `.len()` (O(n) traversal), `[str].join(sep)` (O(elements + output bytes), 4 MiB local cap), and recursive list pattern destructuring (`[]`, `[a, b, ..rest]`) for scalars, `str`, `bytes`, `struct`, `enum`, `T?`, and nested `[[T]]` with exact GC tracing; actor-local `req` handles may be stored in lists; crosses actor message, reply, and `spawn` boundaries recursively (default 1,024 typed nodes, depth 16, 64 KiB bytes — configurable up to 262,144 nodes / 4 MiB via `--message-nodes` and `--message-bytes`; `[int]` uses a fast scalar payload up to 64 inline elements and promotes 4+ elements to a shared slice) |
| `map<K, V>` | Immutable persistent map | Bounded locally to 65,536 entries / 8 MiB; keys are `int`, `str`, or `pid`/`pid<A>`, values cannot be nullable (actor-local `req` handles are allowed); supports `#{ k: v }`, `.len()`, `.is_empty()`, `.keys()`, `.values()`, `.contains(k)`, `.get(k) -> V?`, `.set(k, v)`, `.remove(k)`, and snapshot `for (k, v) in m`; crosses actor message, reply, and `spawn` boundaries recursively (a top-level map uses `1 + 2 * entries` typed nodes, so the default 1,024-node / 64 KiB budget carries up to 511 entries; configurable up to 262,144 nodes / 4 MiB, depth 16; pure-scalar `map<int, int>` and `map<int, bool>` share their immutable HAMT root in O(1) with copy-on-write on mutation while enforcing node budgets and receiver admission); not comparable with `==`/`!=` |

Lists and maps containing [request handles](../actors/cancellation.md) stay in the owning actor. They cannot cross a message, reply or `spawn` boundary.

`[value, ..xs]` creates a new list with `value` at the front and `xs` as its shared tail. If `xs` is `[1, 2]`, then `let ys = [3, ..xs]` gives `ys` the value `[3, 1, 2]` and leaves `xs` unchanged. If you declared `xs` with `var`, use `xs = [3, ..xs]` to rebind it to the new list.

```wings
actor Visits {
  state counts: map<int, int> = #{}
  on visit(id: int) -> int {
    let next = (counts[id] ?? 0) + 1
    counts[id] = next
    next
  }
}
```

`entries[key]` is `entries.get(key)` and returns `V?`. For JSON, `doc["key"]` and `doc[index]` select `get` and `at`; a missing entry yields `null`, while an explicit JSON null remains a document. `items[index]` on a typed list uses a zero-based `int` index. A negative or out-of-range index yields `null`. Nullable elements stay nullable. The receiver and index are evaluated once, in that order. List access walks to the position in O(n) time; use `for` instead of repeatedly indexing a list.

For a `var` or `state` map—or a struct field path rooted at one, such as `cfg.counts[id]`—`counts[id] = next` rebinds the root to the updated map, and `cfg.counts[id] ??= 0` initializes the entry only when the key is missing (evaluating to `()`). In both forms the receiver path and key are evaluated once; for `??=`, the right-hand side is evaluated and written back only when the key is absent, leaving prior snapshots untouched. `??=` is restricted to map subscripts and does not apply to plain nullable variables; incrementing a counter still uses `counts[id] = (counts[id] ?? 0) + 1`. Use `counts = counts.remove(id)` to delete a key; `null` and compound subscript assignments are not supported.

## Importing list helpers

Import `reverse`, `take`, `drop` and `concat` from [standard/lists](../../examples/standard/lists.wings). These generic functions preserve the input lists.

```wings
import "./standard/lists" { reverse, take, drop, concat }

fn rotate<T>(items: [T], count: int) -> [T] {
  concat(drop(items, count), take(items, count))
}
```

`reverse(items)` reverses the order in linear time. `take(items, count)` returns the prefix and `drop(items, count)` shares the remaining tail. Both treat negative counts as zero and stop at the end of the list. `concat(left, right)` preserves order and shares the right tail; its cost is proportional to the length of `left`.

## Synchronous callbacks

```wings
fn sum_positive(items: [int]) -> int {
  items.filter(|item| item > 0).fold(0, |acc, item| acc + item)
}
```

Inline `|item| expression` callbacks infer parameter and result types. They capture values at the call site and cannot reassign captures, escape into state or messages, or return from the enclosing function. Asynchronous replies have separate capture rules. Named, explicitly typed local closures with or without captures can be passed as [function values](functions.md) within one actor.

`items.map(transform)` and `items.filter(predicate)` produce lists in input order. `fold(initial, step)` passes the accumulator and element, or the accumulator, key and value for a map snapshot. Empty inputs return the initial value. The receiver and initial value are evaluated once. Loops retain preemption checks.

`find`, `any` and `all` test elements from left to right. `find` returns the first match or `null` (a matching `null` also stops the search). `any` stops on the first true predicate; `all` stops on the first false predicate. On empty lists they return `null`, `false` and `true` respectively.

For `[int]` and `[float]`, `sum()` adds from zero in input order using ordinary `+` rules. `min()` and `max()` return `null` for empty lists and reject non-finite floats. `items.len()` counts list elements in O(n) time (use `is_empty()` to test emptiness). For `[str]`, `parts.join(sep)` joins strings with `sep` in O(elements + output bytes) time with at most one output buffer (empty list returns `""`, single item is returned as-is, empty items and empty separators are preserved, and results over 4 MiB fail). `table.keys()` and `table.values()` return lists of snapshot keys and values (retaining duplicate values). Neither map iteration nor `keys()` / `values()` guarantees order.

`items.sort()` returns an ascending, stable list of at most 256 integers or finite floats. Equal keys retain their original order, including signed zeros. Larger inputs and non-finite values fail. Bottom-up merge sort takes O(n log n) time and O(n) live temporary list space. Runs and output share the actor's managed heap quota; the input snapshot remains unchanged. A tight quota can fail before the item limit.

`orders.filter(|order| order.paid).map(|order| order.price).sum()` runs in one pass. Only direct projections, literals and simple ordered predicates that cannot fault qualify. Calls, checked arithmetic or a separately bound stage retain separate loops and their original failure order.

For `fused`, `staged` and a direct loop over the same 16 positive integers in `examples/collection-callbacks.wings`, five alternating local release batches of 2,000 calls with `transfer-probe` returned 136 each time. Median times were 7.24, 8.89 and 7.51 ms, native allocations per call 2.016, 2.079 and 2.016, and process native heap peaks 44,704, 44,720 and 44,704 bytes respectively. Inputs were literals; the counts include invocation overhead, not individual GC objects.

## Open design questions

- **TODO: Higher-order collections.** Before adding `sort_by`, `group_by`, `flat_map` or map merging, test repeated use cases in Wings packages. Specify sort stability, intermediate allocations, key constraints and duplicate-key policy without relying on map iteration order.

- **TODO: Map comparison and traversal.** Evaluate `==` and `!=` for comparable values independently of iteration order. Assess whether applications that need reproducible output require an explicit ordered traversal.
- **TODO: Repeated indexing.** Repeated list lookups and [string slices](types.md) can turn a linear scan into quadratic work. Compare indexed persistent sequences and Unicode scalar indexes against sequential traversal, including index construction and retained memory.

## Paged integers

`examples/standard` is an importable Wings library. `packed(length)` creates a logically zeroed `PackedArray`, `read_int(array, index)` reads it and `write_int(array, index, value)` returns a new value. Indices start at zero. Out-of-bounds access fails. A page holds 512 big-endian integers and takes 4 KiB on first write. The internal map and its snapshots are immutable and subject to heap slots, quotas and GC.

`examples/packed-array.wings` keeps 100,000 integers in one actor without per-item isolation. On the same machine a full pass of updates with stride 7,919 modulo 100,000 took a median 94.37 ms across five warmed batches. A sequential sum took 0.56 ms. A separate single-batch process peaked at about 5.28 MiB RSS. Replacing a shared page per update produces an estimated 390.6 MiB of page data per batch, not resident memory. Raise the step and heap limits for this batch, e.g. `--max-steps 50000000 --heap-records 1024`.

## Byte buffers

| Type | Description | Bounds & Semantics |
|---|---|---|
| `bytes` | Immutable byte buffer | `0..=4 MiB` (`4,194,304` bytes) per local value (source literals are capped at 64 KiB; cross-actor messages default to 64 KiB and can be raised up to 4 MiB; hostcalls stay capped at 64 KiB); supports `b"..."`, `bytes::fill(len, byte)`, `.len()`, `.at(i)`, `.set(i, byte)`, half-open range slicing `buf[start..end]` / `buf[..end]` / `buf[start..]` (`0 <= start <= end <= len`), `bytes + bytes`, and big-endian `.i64_at(offset)` / `.set_i64(offset, value)` |

`bytes::fill(8, 0).set_i64(0, 42).i64_at(0)` yields `42`.

`data.contains(part)`, `data.starts_with(part)`, `data.ends_with(part)`, and `data.index_of(part)` compare bytes exactly. Empty patterns match (`index_of(b"")` returns `0`, absent returns `null`). `data.try_to_str()` decodes UTF-8 into `str?`, returning `null` on invalid UTF-8 (memory, budget, and cancellation faults still fail the handler) and `""` on empty input. `data.to_hex()` emits lowercase digits; `bytes::from_hex(text)` accepts digit pairs in either case. `data.to_base64()` and `bytes::from_base64(text)` use the standard alphabet with required padding and zero padding bits, without whitespace. `data.to_base64url()` and `bytes::from_base64url(text)` use RFC 4648 section 5 unpadded URL-safe Base64 (`-` / `_`, rejecting `=`, `+`, `/`, whitespace, and non-zero trailing bits).

For cryptographic authentication and digests, `data.sha256()` returns a 32-byte FIPS 180-4 SHA-256 digest, `data.hmac_sha256(key)` returns a 32-byte RFC 2104 HMAC-SHA-256 tag (accepting keys of any length), and `left.ct_eq(right)` compares equal-length buffers in constant time (returning `false` immediately when lengths differ). All three run in 256-byte chunks with cooperative preemption and cancellation checkpoints.

For a URL component, `data.url_encode()` escapes all but ASCII letters, digits and `-._~`. `bytes::url_decode(text)` decodes `%HH`, leaving `+` unchanged. All three decoders return `bytes?`: invalid syntax returns `null`, empty input gives empty bytes, and the result need not be UTF-8. Output over 4 MiB fails before allocation. See [encoding examples](../../examples/stdlib.wings) and [configuration and limits](../applications/limits.md).

`let frame = <<b"WG", 4:u8, id:i64be, payload.len():u16be, payload:bytes>>` builds one buffer from at most 16 segments. Fixed byte literals `b"..."` write their raw bytes without `:bytes`. Every integer segment requires an explicit width (`u8`, `u16be`, `u16le`, `u32be`, `u32le`, or `i64be`): out-of-range literals or constants are compile errors and out-of-range dynamic values trigger a managed fault without truncation. `bytes` copies a buffer (`:bytes(n)` is pattern-only). The 4 MiB local buffer limit applies to the entire frame. Use `for byte in frame` to read integers in order, or [match a frame](patterns.md) to decode fields.
