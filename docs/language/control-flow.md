---
order: 5
---

# Conditions and loops

Use `if` as an expression when both branches produce a value. Use `while` when the stopping condition depends on the previous step.

```wings
fn positive_sum(values: [int]) -> int {
  var total = 0
  for value in values {
    if value <= 0 { continue }
    total += value
  }
  total
}
```

## Iteration

`for item in items { ... }` traverses an immutable `[T]` list without allocating an iterator, `for (k, v) in entries { ... }` iterates over the entry-time snapshot of a `map<K, V>` (order unspecified), and `start..end` / `start..=end` iterate exclusive/inclusive integer ranges. All forms keep loop safepoints.

## Early exits

`return expr` exits the enclosing `fn` or handler through the normal commit path (bare `return` followed by a newline returns `()`; multiline returns use `return ( ... )`). Inside loops, `break` exits the innermost loop and `continue` advances to the next iteration (updating range/list cursors safely and hitting loop safepoints). `let <pattern> = expr else { ... }` binds matched names into the remaining block scope and requires the `else` block to diverge (`return`, `break`, `continue`, or `fail`).
