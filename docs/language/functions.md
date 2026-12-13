---
order: 4
---

# Functions and recursion

Both top-level `fn` / `pub fn` and actor-local `fn` items operate on parameters, local bindings, and sibling `fn` calls (without implicitly mutating actor `state`), supporting direct and mutual recursion. Every call validates remaining native stack space and execution step budgets while maintaining exact cross-frame GC roots.

## A recursive function

```wings
fn sum(n: int) -> int {
  if n <= 0 { 0 } else { n + sum(n - 1) }
}

actor Totals { on result -> int => sum(5) }
```

`result` returns `15`. If depth depends on untrusted input, bound it or use a [loop](control-flow.md).
