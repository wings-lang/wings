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

## Conditional bindings

```wings
if let user = users[id] && user.active && let score = user.score {
  return score
}
while let [head, ..tail] = rest && head >= 0 {
  rest = tail
  total += head
}
```

After an initial `let`, join up to 16 conditions in total with `&&`. Each value is evaluated once from left to right. A failed pattern or false condition immediately selects `else` or exits the loop. Bindings are visible only in later conditions and the success block. Put `&&` inside parentheses when it is part of a value. `while let` repeats the tests after each iteration and `continue`, retaining the loop safepoint. See `examples/condition-chains.wings`.

## Iteration

`for item in items { ... }` traverses an immutable `[T]` list without allocating an iterator, `for (k, v) in entries { ... }` iterates over the entry-time snapshot of a `map<K, V>` (order unspecified), and `start..end` / `start..=end` iterate exclusive/inclusive integer ranges. All forms keep loop safepoints.

## Early exits

`return expr` exits the enclosing `fn` or handler through the normal commit path (bare `return` followed by a newline returns `()`; multiline returns use `return ( ... )`). Inside loops, `break` exits the innermost loop and `continue` advances to the next iteration (updating range/list cursors safely and hitting loop safepoints). Prefix a loop with `'name:` to label it; `break 'name` and `continue 'name` target that loop, including from nested loops. Labels are unique within their enclosing loops. `let <pattern> = expr else { ... }` also supports `&&` conditional binding chains (e.g. `let current = inflight && current == id else { return }`), short-circuiting left to right; even when the first binding is irrefutable, a failed subsequent condition enters `else`, which must diverge (`return`, `break`, `continue`, or `fail`).
