---
order: 3
---

# Variables and state

Use `let` for a binding that stays fixed, `var` for a local you can reassign, and `state` for a value that survives a handler return.

```wings
actor Score {
  state points = 0
  on award(base: int, bonus: bool) -> int {
    let previous = points
    var delta = base
    if bonus { delta += 1 }
    points = previous + delta
    points
  }
}
```

## Commit boundary

Each `actor` may declare up to 16 state fields (with type inference from initializers). Assignments during a handler mutate candidate state only; **state updates and replies commit atomically only on normal handler return**, preserving prior committed state on arithmetic faults, quota exhaustion, or budget cancellation.

[Errors and effects](../actors/errors.md)
