# Language Design (`wings-lang`)

**English** | [简体中文](zh/language.md) · [Back to Overview](../README.md) · [Architecture](architecture.md) · [Runtime](runtime.md)

`wings-lang` is a statically typed language tailored for stateful microprocesses: all business values are immutable, actors interact exclusively via asynchronous messages, there is no shared mutable memory, and handlers never block on selective `receive` or synchronous `await`.

> **Evolution Note**: During `0.0.x`, syntax and built-ins evolve directly toward clarity and conciseness without retaining legacy transitional forms.

## Complete Example: Multi-Actor Session Service

The following example (from [`examples/session-service.wings`](../examples/session-service.wings)) demonstrates shared `struct` definitions, nullable `pid<Actor>` state, `spawn`, `monitor`, `send_after`, and asynchronous `.ask` reply callbacks:

```wings
struct SessionCommand {
  session_id: int,
  prompt: str,
}

struct SessionStatus {
  alive: bool,
  turns: int,
  restarts: int,
  ticks: int,
  last_reply: str,
}

actor SessionWorker {
  state turns = 0
  state parent: pid? = null

  on attach(owner: pid) -> pid {
    parent = owner
    self
  }

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" {
      fail("boom")
    }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }

  on ping_parent {
    if parent != null {
      self.send_after(5ms, noop)
    }
  }

  on noop {}
}

actor SessionManager {
  state worker: pid<SessionWorker>? = null
  state bound_ok = false
  state turns = 0
  state restarts = 0
  state ticks = 0
  state last_reply = "idle"

  on boot -> bool {
    if worker == null {
      let w = spawn SessionWorker()
      worker = w
      w.monitor(on_worker_down)
      w.ask(attach(self), timeout: 500ms, then: on_attached);
      self.send_after(10ms, heartbeat)
    }
    true
  }

  on heartbeat {
    ticks += 1
  }

  on reply on_attached(id: req, res: Reply<pid>) {
    if let w = worker {
      match res {
        Reply::Ok(who) => {
          if who == w {
            bound_ok = true
            w.tell(ping_parent)
          }
        }
        _ => {}
      }
    }
  }

  on down on_worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    if let w = worker {
      if dead == w {
        match reason {
          ExitReason::Normal => {}
          _ => {
            restarts += 1
            let next = spawn SessionWorker()
            worker = next
            next.monitor(on_worker_down)
            next.ask(attach(self), timeout: 500ms, then: on_attached);
          }
        }
      }
    }
  }

  on dispatch(cmd: SessionCommand) -> bool {
    if let w = worker {
      w.ask(step(cmd), timeout: 500ms, then: on_step_done);
      true
    } else {
      false
    }
  }

  on reply on_step_done(id: req, res: Reply<str>) {
    match res {
      Reply::Ok(text) => {
        turns += 1
        last_reply = text
      }
      Reply::Timeout => { last_reply = "err:timeout" }
      Reply::Cancelled => { last_reply = "err:cancelled" }
      Reply::Dead => { last_reply = "err:dead" }
      Reply::Failed(_) => { last_reply = "err:failed" }
    }
  }

  on status -> SessionStatus => SessionStatus {
    alive: worker != null && bound_ok,
    turns,
    restarts,
    ticks,
    last_reply,
  }
}
```

## Type System

| Type | Description | Bounds & Semantics |
|---|---|---|
| `int` | 64-bit signed integer (`i64`) | Checked add/sub/mul/neg/div/rem; bitwise `&`, `\|`, `^`, `<<`, `>>` (shifts require `0..64`, `>>` is arithmetic/sign-extending); overflow, division by zero, or out-of-range shift triggers a managed fault |
| `bool` | Boolean `true` / `false` | Supports `!`, short-circuit `&&` / `\|\|`, and `==` / `!=` |
| `()` | Unit value `()` | Result type of one-way handlers and unit expressions |
| `str` | Immutable UTF-8 string | `0..=64 KiB` per value; supports escapes, `f"..."` interpolation, `+`, equality, and Unicode scalar `.len()` / `.at(i)` / `.slice(start, len)` |
| `bytes` | Immutable byte buffer | `0..=64 KiB` per value; supports `b"..."`, `bytes::fill(len, byte)`, `.len()`, `.at(i)`, `.set(i, byte)`, `.slice(start, len)`, `bytes + bytes`, and big-endian `.i64_at(offset)` / `.set_i64(offset, value)` |
| `[T]` | Immutable persistent list | Supports `[a, b, ..tail]`, `.is_empty()`, `.push(v)`, and recursive list pattern destructuring (`[]`, `[a, b, ..rest]`) for scalars, `str`, `bytes`, `struct`, `enum`, `T?`, and nested `[[T]]` with exact GC tracing; crosses actor message, reply, and `spawn` boundaries recursively (bounded to 1,024 nodes, depth 16, 64 KiB bytes; `[int]` uses a fast scalar payload up to 64 elements) |
| `map<K, V>` | Actor-local immutable persistent map | Bounded to 1,024 entries / 64 KiB; keys are `int`, `str`, or `pid`/`pid<A>`, values cannot be nullable or contain `req`; supports `#{ k: v }`, `.len()`, `.contains(k)`, `.get(k) -> V?`, `.set(k, v)`, `.remove(k)`, and snapshot `for (k, v) in m`; actor-local only (not cross-actor serializable, not comparable with `==`/`!=`) |
| `struct` | Top-level shared or actor-local record | Nominal typing; up to 32 schemas per actor and 8 fields per schema; supports named literals and `Struct { field: v, ..base }` functional updates |
| `enum` | Algebraic data type (unit, tuple, named variants) | Nominal tagged union with exact GC root tracking; constructed via `Enum::Variant(...)` and destructured exhaustively with `match` |
| `T?` | Nullable optional value | Wraps any value type (including `pid<Actor>?`, `int?`, `str?`, structs, enums); accepts `null` and narrows via `if let x = opt`, `match`, or short-circuit `opt ?? fallback` |
| `pid` / `pid<Actor>` | Non-null untyped / statically typed process handle | Non-null by default (use `pid<Actor>?` for nullable handles); supports `==` / `!=`; a bare `pid` can be stored, compared and monitored but never messaged |
| `req` / `req?` | Request capability | Returned by `.ask`, passed to `on reply` handlers, and supports idempotent `.cancel()`. Direct `state inflight: req? = null` is allowed for single-inflight tracking; `req` cannot be sent across actors or stored inside structs, enums, lists, or maps |
| `Reply<T>` / `ExitReason` | Built-in completion & monitor enums | `Reply::Ok(T) \| Timeout \| Dead \| Failed \| Cancelled` for `on reply`; `ExitReason::Normal \| Failed \| Cancelled \| Killed` for `on down` callbacks |

## Reserved Words and Names

- **Hard keywords**: `actor`, `struct`, `enum`, `const`, `type`, `pub`, `import`, `state`, `on`, `fn`, `let`, `var`, `if`, `else`, `while`, `for`, `in`, `match`, `return`, `break`, `continue`, `self`, `spawn`, `null`, `true`, `false`. They cannot be identifiers.
- **Contextual syntax**: `reply` and `down` are modifiers in `on reply <handler>` and `on down <handler>`, and `supervisor` / `strategy` / `max_restarts` / `within` / `child` / `restart` are contextual in supervisor declarations, while remaining valid identifiers elsewhere. `timeout:` and `then:` are labels in `.ask`, not global keywords. `_` is a discard or wildcard, not a binding.
- **Built-in names**: `int`, `bool`, `str`, `bytes`, `pid`, `req`, `map`, `Reply`, and `ExitReason` are reserved as type names; `fail`, `gc`, and `hostcall` are reserved as function names. Such names can still be value bindings: `let gc = 0` does not change what `gc()` calls. Methods like `.ask`, `.tell`, `.send_after`, `.monitor`, and `.cancel` are not global keywords.

## State, Functions & Control Flow

- **Multiple `state` Bindings**: Each `actor` may declare up to 8 state fields (with type inference from initializers). Assignments during a handler mutate candidate state only; **state updates and replies commit atomically only on normal handler return**, preserving prior committed state on arithmetic faults, quota exhaustion, or budget cancellation.
- **Statements & Expressions**: Newlines or `;` separate statements. A final expression without `;` supplies the block's value. End it with `;` to discard the result in a `()` block, including a one-way handler, a loop body, or a branch of `if` without a final `else`. Supports immutable `let` and mutable `var` bindings, nested struct field updates on `var` / `state`, `if / else if / else`, `while`, pipe expressions `x |> fn_call(arg)` (pass `x` as the first argument), and compound assignment (`+=`, `-=`, `*=`, `/=`, `%=`).
- **Managed Functions & Bounded Recursion**: Both top-level `fn` / `pub fn` and actor-local `fn` items operate on parameters, local bindings, and sibling `fn` calls (without implicitly mutating actor `state`), supporting direct and mutual recursion. Every call validates remaining native stack space and execution step budgets while maintaining exact cross-frame GC roots.
- **Field Shorthand**: `Point { x, y, ..base }` reads the in-scope `x` and `y` bindings and takes other fields from `base`.
- **Duration Literals**: `10ms`, `2s`, `1m`, and `1h` are checked `int` constants in milliseconds. They can be used wherever an `int` is expected, including timer and request timeouts.
- **Constants & Transparent Type Aliases**: Top-level `[pub] const NAME [: T] = expr` evaluates compile-time `int`, `bool`, and duration expressions (rejecting cycles, overflow, division by zero, and out-of-range shifts). Top-level `[pub] type Alias = Target` defines a transparent alias that expands recursively for all storability, transferability, and map-key checks. Both follow `pub` / `import` module visibility rules.
- **Operator Precedence**: From tightest to loosest: unary `!` / `-` > `* / %` > `+ -` > `<< >>` > `&` > `^` > `|` > non-chaining comparisons (`== != < <= > >=`) > `&&` > `||` > `??` > `|>`. Nested generic angle brackets such as `map<int, pid<Worker>>` and `Reply<pid<Worker>>` split `>>` automatically.
- **Iteration**: `for item in items { ... }` traverses an immutable `[T]` list without allocating an iterator, `for (k, v) in entries { ... }` iterates over the entry-time snapshot of a `map<K, V>` (order unspecified), and `start..end` / `start..=end` iterate exclusive/inclusive integer ranges. All forms keep loop safepoints.
- **Pattern Matching & Optionals**: `match value { pattern => expr, ... }` supports integer, boolean and string literals, nested `enum` variant destructuring (`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`), nullable `T?` (`null` / binding), recursive list patterns (`[]`, `[a, b, ..rest]`, `[a]`), or-patterns (`A(x) | B(x)`), pure boolean guards (`pat if cond => ...`), and `_` as a fallback. A match must cover every input without relying on guarded arms; `bool`, `enum` (including variant-aggregated nested patterns), `T?`, and list matches can do so without `_`. Unreachable arms are rejected. `if let <pattern> = expr { ... }` accepts any pattern (including `T?`, enums, lists, and or-patterns), and `opt ?? fallback` short-circuits when `opt` is non-null.
- **Early Exit & Guard Statements**: `return expr` exits the enclosing `fn` or handler through the normal commit path (bare `return` followed by a newline returns `()`; multiline returns use `return ( ... )`). Inside loops, `break` exits the innermost loop and `continue` advances to the next iteration (updating range/list cursors safely and hitting loop safepoints). `let <pattern> = expr else { ... }` binds matched names into the remaining block scope and requires the `else` block to diverge (`return`, `break`, `continue`, or `fail`).
- **Managed Failure**: `fail()` and `fail("message")` have the diverging never type (`!`), so they can appear in any value-producing branch (`if`/`match` arms, `??` fallback). They raise a managed fault while leaving committed state and already-dispatched effects intact.
- **Cross-File Modules**: Top-level `struct`, `enum`, `actor`, `supervisor`, `fn`, `const`, and `type` items are file-private by default and exported with `pub`. Files import explicit symbols via `import "./path" { ItemA, ItemB }`. `wings-compile check`, `build`, and `build-app` resolve imports topologically, reject cycles (`M003`) and private/missing imports (`M004`/`M005`), and bundle all reachable actors. Loading is bounded to import depth 64, 1,024 modules, and 32 MiB of total source; exceeding a budget reports `M009` at the importing file and span (or at the entry file for an oversized entry).
- **Editor Rename**: `wings-lsp` checks the affected module graphs before and after renaming. It rejects edits if a graph has errors or a reference would resolve to a different declaration. Renaming a value used in field shorthand expands it to `field: new_name`.

## Messaging, Timers & Monitoring

- **One-Way Casts vs. Typed Requests**:
  - `on msg(args...) { ... }` (without `->`) accepts asynchronous one-way casts;
  - `on msg(args...) -> ReplyType { ... }` (including `-> ()`) handles request-reply calls, with `on msg -> T => expr` shorthand for single-expression handlers.
- **Cross-Actor Operations**:
  - `spawn TargetActor(args...)` creates a child actor with immutable constructor parameters declared on `actor TargetActor(params...)` and returns `pid<TargetActor>`. Constructor parameters are scoped strictly to `state` initializers; arguments are validated and quotas reserved before publishing the child PID, and a failing initializer refunds quotas without publishing a PID. Self-spawning writes the current actor's name (`spawn SelfActor(args...)`), and `self` refers to the current actor, both typed `pid<SelfActor>` so they can always be messaged directly.
  - `target.tell(msg(args...))` enqueues a non-blocking one-way message. The target must be a statically typed `pid<Actor>`: a bare `pid` carries no actor evidence, so `.tell`, `.ask` and `.send_after` on it are rejected at compile time rather than silently resolved against the current actor's handler table. Typed pids widen implicitly into bare `pid` bindings, but bare pids never narrow back into `pid<Actor>`.
  - `target.ask(msg(args...), timeout: ms, then: on_done)` (or `then: on_done(ctx_args...)`) submits a non-blocking request. Once accepted, completion is delivered to `on reply on_done(id: req, res: Reply<ReplyType>, ctx_params...)`. Context arguments are evaluated at the call site, carried across the request lifecycle, and delivered on every outcome (`Ok`, `Timeout`, `Dead`, `Failed`, `Cancelled`). Submission rejection (for example, the target's message quota is exhausted) fails at the call site and does not deliver a callback.
  - `==` / `!=` on pid values is symmetric: operands must overlap in either direction (identical types, `null` against any `pid?`, or a typed pid against bare `pid`); pids of two different actors never compare.
- **Timers, Monitors & Hostcalls**:
  - `target.send_after(delay_ms, msg(args...))` (or `self.send_after(...)` for self-timers) schedules a delayed one-way message.
  - `target.monitor(on_down_handler)` returns `()`, watches a target actor, and delivers `on down on_down_handler(dead: pid<TargetActor>, reason: ExitReason)` once if the target has already exited or terminates later. Both `on reply` and `on down` are system-only callbacks and cannot be targeted by `.tell`, `.ask`, `.send_after`, or host calls.
  - `hostcall(capability, payload, timeout_ms) -> bytes` invokes an explicitly granted host callback inline on the actor worker. The callback must be bounded and nonblocking; its deadline is cooperative and cannot interrupt native code.
- **Effect Commit Boundary**: `spawn`, `.tell`, `.ask`, `.send_after`, `.monitor`, and `hostcall` take effect and charge quotas immediately at the call site; if the handler subsequently faults, already-dispatched messages and spawned children are not rolled back (no cross-process distributed transactions).

---

## Next-Stage Syntax Evolution Design (`0.1` Plan)

> **Status Note**: The sections above describe current `0.0.x` behavior. The sections below describe remaining work and extensions to that behavior.

### Design Principles & Non-Goals

1. **Preserve Runtime Invariants**: All business values remain immutable with zero shared mutable memory across actors; every new value representation must support bounded, exact GC root scanning and cross-message boundary validation.
2. **Keep the Non-Blocking Event Model (Non-Goal)**: Wings will **not** add blocking selective `receive` or synchronous `await`. Handlers never hold native coroutine stacks across remote waits, preserving 100% stack-pool return for idle microprocesses and keeping resident memory low.
3. **Keep the Surface Area Restrained (Non-Goal)**: Wings will **not** add traits/inheritance, macro systems, implicit type coercions, or complex lifetime annotations; syntax additions focus strictly on high-frequency, statically verifiable stateful-actor patterns.
4. **Zero Legacy Baggage**: As `0.1` features land, transitional `0.0.x` forms (raw `status: int` in `on reply`, implicitly nullable `pid<Actor> = null`, `let _ = 1 / 0` fault triggers) are removed outright rather than maintained in parallel.

### Phased Feature Specification

#### Phase 1: Ergonomic Foundation (Frontend / IR / LSP)

Completed: field shorthand, duration literals, list `for`, and the diverging never type (`!`) for `fail()` / `fail("message")`, which can appear in value-producing branches.

#### Phase 2: Type-Safety Leap (ADTs, Exhaustive Matching & No Magic Numbers)

Eliminates ad-hoc boolean flags and raw `status == 0` / `reason != 0` integer codes from actor state machines:

1. **Algebraic Data Types (`enum`)**:
   - Supports unit variants and payload variants (named or positional):
     ```wings
     enum WorkerState {
       Idle,
       Busy(started_at: int),
       Crashed(reason: ExitReason),
     }
     ```
   - Bounded by schema and field limits aligned with `struct`; stored on the managed heap as tagged fixed-layout records so the exact GC scans active reference fields by tag. A `req` remains a non-storable capability; stateful correlation needs a separate data identifier that does not authorize cancellation.
2. **Exhaustive `match` Expressions**:
   - Extends existing `match` to destructure `enum` and `T?`, with compile-time exhaustiveness and reachability checks. Enum variants use `::`, while `.` remains for instance members:
     ```wings
     match res {
       Reply::Ok(text) => { turns += 1; last_reply = text }
       Reply::Timeout => { last_reply = "timeout" }
       Reply::Cancelled => { last_reply = "cancelled" }
       Reply::Dead => { last_reply = "dead" }
       Reply::Failed(_) => { last_reply = "failed" }
     }
     ```
3. **General Nullable Types `T?` & Null Coalescing `??`**:
   - First make `pid<Actor>` non-null and use `pid<Actor>?` for nullable handles, with `if let x = opt` and `match` to narrow them. A non-null handle does not guarantee the actor is alive. Generalize to other value types (e.g. `str?`, `int?`) and short-circuit `opt ?? fallback` after PID narrowing works end to end.
4. **Typed `Reply<T>` and `ExitReason`**:
   - Replaces raw integer status codes in `on reply` with `on reply on_done(id: req, res: Reply<T>)` using built-in enums:
     ```wings
     enum Reply<T> {
       Ok(T),
       Timeout,
       Dead,
       Failed(ExitReason),
       Cancelled,
     }

     enum ExitReason {
       Normal,
       Fault(str),
       OutOfMemory,
       BudgetExceeded,
       Killed,
     }
     ```
   - `Reply<T>` covers only accepted requests. Submission failures such as an exhausted message quota remain synchronous managed faults, not completion variants. Cancellation after submission races with completion and timeout; define and test which outcome wins before exposing the typed API.
   - Upgrades `monitor` down handlers to `on on_worker_down(dead: pid<SessionWorker>, reason: ExitReason)`.

#### Phase 3: Multi-File Module System (Roadmap M1)

Scales `wings-lang` from single-file programs to modular multi-file applications integrated with `build-app` and `wings-lsp`:

- **Private-by-Default + `pub` Exports**: Top-level `const`, `type`, `struct`, `enum`, `actor`, `supervisor`, and `fn` items are file-private unless marked `pub`.
- **Static Explicit `import`**:
  ```wings
  import "./types.wings" { SessionCommand, SessionStatus }
  import "./worker.wings" { SessionWorker }
  ```
- **Acyclic Module Graph**: Import cycles are rejected at compile time; modules are resolved in topological order with zero dynamic runtime loading overhead.
- **Optional project file (source tree)**: Given `lib/math.wings` with `pub fn square(x: int) -> int => x * x`, place this `wings.json` at the project root:
  ```json
  { "entry": "src/main.wings", "dependencies": { "math": "lib/math.wings" } }
  ```
  In `src/main.wings`:
  ```wings
  import "@math" { square }
  actor Main { on run -> int => square(4) }
  ```
  Run `wings-compile check .` or `wings-compile build-app . -o app` at the root. `check`, `build`, and `build-app` accept a project directory, `wings.json`, or a source file. A source file remains the entry and uses the nearest ancestor manifest for aliases. Manifest paths are relative to the manifest and must end in `.wings`. The optional `dependencies` table maps names to local files only. Ordinary imports resolve from the importing file, with an optional `.wings` suffix. No registry, downloads, or version resolution are involved.
- **Editor scope**: `wings-lsp` follows imports from the configured entry and from open files outside its graph. Without a manifest, open files are the roots. Open text overrides disk until close. Saving or receiving a client file-change notification refreshes disk dependencies. Hover, definition, references, diagnostics, and rename cover these graphs, including explicit import sites. Completion respects visibility; document symbols stay local. The server does not scan unrelated files for callers.

#### Phase 4: Parameterized Spawn, Declarative Supervision & Generic Lists (Roadmap M2)

Eliminates post-`spawn` half-initialized windows (`boot` / `attach` handshakes), replaces manual `monitor` restart boilerplate, and generalizes list payloads:

1. **Parameterized `spawn` (Implemented)**:
   - Actors declare immutable constructor parameters usable directly in `state` initializers (`actor SessionWorker(owner: pid<SessionManager>)`), and callers construct them with `spawn SessionWorker(self)`. Arguments are validated and quotas reserved before publishing the child PID; if initialization fails, no PID is published and quotas are refunded.
2. **Declarative `supervisor` Trees (Implemented)**:
   - Replaces hand-rolled `monitor` + restart counters with declarative `supervisor` declarations compiled directly into `bundle.json` manifests and enforced by `wings-vm`'s bounded restart engine:
     ```wings
     supervisor SessionSupervisor {
       strategy: one_for_one
       max_restarts: 5
       within: 30s

       child worker: SessionWorker(self) restart: transient
     }
     ```
   - Supports `one_for_one` / `one_for_all` strategies, `permanent` / `transient` / `temporary` child restart policies, atomic startup rollback, child PID query requests (`sup.ask(worker(), ...)` returning `pid<Child>?`), old PID invalidation after restart, and upward termination propagation (to `on down` monitors or parent supervisors) when rolling-window intensity exceeds `max_restarts` / `within`.
3. **Generic Immutable Lists `[T]` (Implemented)**:
   - Both actor-local and cross-actor generic `[T]` lists (including `[str]`, `[Struct]`, `[Enum]`, `[T?]`, `[[T]]`) are implemented with exact GC traversal and bounded cross-actor serialization.

### Single-Inflight Session Example (`examples/session-single-inflight.wings`)

A runnable multi-actor example combining `pub const`, parameterized `spawn`, `req?` state, `let ... else`, reply context `then: step_done(cmd.session_id)`, idempotent `.cancel()`, and `on down` (see [`examples/session-single-inflight.wings`](../examples/session-single-inflight.wings)):

```wings
pub const STEP_TIMEOUT = 500ms

pub struct SessionCommand {
  session_id: int,
  prompt: str,
}

pub actor SessionWorker(owner: pid<SessionManager>) {
  state parent = owner
  state turns = 0

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" { fail("boom requested") }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }
}

pub actor SessionManager {
  state worker: pid<SessionWorker>? = null
  state inflight: req? = null
  state last_reply = "idle"

  on boot -> bool {
    if worker != null { return false }
    let child = spawn SessionWorker(self)
    child.monitor(worker_down)
    worker = child
    true
  }

  on dispatch(cmd: SessionCommand) -> bool {
    let target = worker else { return false }
    if inflight != null { return false }
    inflight = target.ask(
      step(cmd),
      timeout: STEP_TIMEOUT,
      then: step_done(cmd.session_id)
    )
    true
  }

  on cancel_inflight {
    let pending = inflight else { return }
    pending.cancel()
    inflight = null
    last_reply = "cancel_requested"
  }

  on reply step_done(id: req, session_id: int, res: Reply<str>) {
    let current = inflight else { return }
    if id != current { return }
    inflight = null
    last_reply = match res {
      Reply::Ok(text) => f"[{session_id}] {text}"
      Reply::Timeout => "err:timeout"
      Reply::Cancelled => "err:cancelled"
      Reply::Dead => "err:dead"
      Reply::Failed(_) => "err:failed"
    }
  }

  on down worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    let current = worker else { return }
    if dead != current { return }
    worker = null
    inflight = null
    if let ExitReason::Normal = reason { return }
    last_reply = "err:worker_down"
  }

  on status -> str => last_reply
}
```

### Implementation Sequence & Crate Boundaries

All phases strictly preserve the acyclic workspace graph (`wings-lsp` never depends on IR/LLVM/VM; `wings-vm` never depends on frontend/sema/IR/LLVM/`wings-compile`):

| Phase | Target Milestone | Primary Crates | Status & Acceptance Criteria |
|---|---|---|---|
| Phase 1 | `0.1-alpha` | Frontend, compiler and runtime | **Completed** — `fail` diverging never type (`!`) works in value-producing branches while preserving state rollback and already-dispatched effects |
| Phase 2 | `0.1-beta` | Full compiler pipeline + `wings-abi`, `wings-vm` | **Completed** — `enum` with exact GC roots, exhaustive `match` (recursive lists, or-patterns, guards), non-null `pid<Actor>` / nullable `T?` (`if let`, `??`, `let ... else`), `return`/`break`/`continue`, `req?` & reply context, and `Reply<T>` / `ExitReason` |
| Phase 3 | M1 | `wings-source`, `wings-syntax`, `wings-sema`, `wings-compile`, `wings-lsp` | **Completed** — Topological multi-file `import`/`pub` compilation (including `pub const` and `pub type`), cycle & visibility checks, and `build-app` multi-file bundling |
| Phase 4 | M2 | Full compiler pipeline + `wings-abi`, `wings-vm` | **Completed** — Quota-checked parameterized `spawn`, bounded declarative `supervisor` trees, cross-actor generic `[T]`, actor-local persistent `map<K, V>`, `bytes.slice`/`+`, and checked `int` bitwise ops |
