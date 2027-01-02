---
order: 1
---

# Actors and PIDs

At most one worker executes an actor at a time. Typed list replies keep their immutable storage and reservation through delivery. The receiver reconstructs references on its own heap. Actors never share mutable heap pointers.

## Identity

| Type | Description | Bounds & Semantics |
|---|---|---|
| `pid` / `pid<Actor>` | Non-null untyped / statically typed process handle | Non-null by default (use `pid<Actor>?` for nullable handles); supports `==` / `!=`; a bare `pid` can be stored, compared and monitored but never messaged |
| `pid<Service>` | Non-null closed-world service contract handle | Accepts concrete `pid<Actor>` values whose actor declares `impl Service` at `spawn` injection sites; supports `.tell` and `.ask` for contract messages only; single-candidate call sites dispatch directly and multi-candidate sites branch on a compile-time implementation tag |

`==` / `!=` on pid values is symmetric: operands must overlap in either direction (identical types, `null` against any `pid?`, or a typed pid against bare `pid`); pids of two different actors never compare.

## Service contracts

Use `service` (top-level contextual keyword) to declare a message contract (`pub on` signatures without bodies) and `actor Name impl Service` to explicitly satisfy it:

```wings
pub service UserStore {
  pub on put(key: str, value: str) -> bool
  pub on get(key: str) -> str
}

actor MemoryStore impl UserStore {
  pub on put(key: str, value: str) -> bool { ... }
  pub on get(key: str) -> str { ... }
}

actor UserService(store: pid<UserStore>) {
  state store_pid = store
  ...
}
```

`service` contracts are matched by resolved declaration identity across modules (`pub service` / `import`), never by name string or structural duck typing. `pid<Service>` supports actor constructor parameters, actor state, constructor forwarding, nullable `pid<Service>?` (with `null`, `== null`/`!= null`, `if let`, `let ... else`, `??`), actor-local `struct` fields, `map<K, pid<Service>>` values, and `.tell` / `.ask` calls on contract messages; it cannot be compared with another `pid<Service>` via `==` / `!=`, used as a map key, placed in lists/tuples/enums, or sent across actor messages or replies.

## Lifetime

A PID identifies a particular instance, not a business entity. After a restart the old PID is stale. Use [monitor](monitor.md) to track termination.
