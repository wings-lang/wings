---
order: 2
---

# Create an actor

`spawn TargetActor(args...)` creates a child actor with immutable constructor parameters declared on `actor TargetActor(params...)` and returns `pid<TargetActor>`. Constructor parameters are scoped strictly to `state` initializers; arguments are validated and quotas reserved before publishing the child PID, and a failing initializer refunds quotas without publishing a PID. Self-spawning writes the current actor's name (`spawn SelfActor(args...)`), and `self` refers to the current actor, both typed `pid<SelfActor>` so they can always be messaged directly.

## Pass an initial value

```wings
actor Worker(seed: int) {
  state count = seed
  on read -> int => count
}

actor Manager {
  state worker: pid<Worker>? = null
  on boot { worker = spawn Worker(7) }
}
```

Call `boot` once. Assigning another PID does not stop the old worker. For automatic replacement, use a [supervisor](supervisor.md).
