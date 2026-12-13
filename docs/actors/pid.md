---
order: 1
---

# Actors and PIDs

At most one worker executes an actor at a time. Typed list replies keep their immutable storage and reservation through delivery. The receiver reconstructs references on its own heap. Actors never share mutable heap pointers.

## Identity

| Type | Description | Bounds & Semantics |
|---|---|---|
| `pid` / `pid<Actor>` | Non-null untyped / statically typed process handle | Non-null by default (use `pid<Actor>?` for nullable handles); supports `==` / `!=`; a bare `pid` can be stored, compared and monitored but never messaged |

`==` / `!=` on pid values is symmetric: operands must overlap in either direction (identical types, `null` against any `pid?`, or a typed pid against bare `pid`); pids of two different actors never compare.

## Lifetime

A PID identifies a particular instance, not a business entity. After a restart the old PID is stale. Use [monitor](monitor.md) to track termination.
