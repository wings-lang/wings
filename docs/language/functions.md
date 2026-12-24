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

## Defaults, labels and extension methods

```wings
fn label(this: str, prefix: str = "#", suffix: str = "!") -> str => prefix + this + suffix
fn display(name: str) -> str => name.label(suffix: "?")
```

Functions accept positional arguments followed by labels in any order. Each explicit argument runs once in source order, receiver first. Omitted defaults are evaluated at the call site afterwards in declaration order. Use a number, boolean, string, bytes or `null` literal (at most 256 source bytes). Duplicate, unknown and missing required arguments are errors.

A required first parameter named `this` enables method syntax for a visible function, including an explicit import or alias. `name.label()` calls `label(name)`. There is no overloading and an extension cannot replace a built-in on its receiver type. The editor resolves method names and argument labels to the function and its parameters, including across files. Generic functions accept labels but no default values; message handlers and built-ins keep positional arguments.

## Type arguments and field constraints

```wings
protocol HasId { id: int }
struct Job { id: int, label: str }
enum Boxed<T> { Value(T), Empty }
fn get_id<T: HasId>(item: T) -> int => item.id
fn wrap(job: Job) -> Boxed<int> => Boxed::Value(get_id(item: job))
fn read(item: Boxed<int>) -> int => match item { Boxed::Value(id) => id, Boxed::Empty => 0 }
```

Declare templates at file scope. Calls and constructors infer type arguments from their inputs and expected result type. Patterns use the matched value's type. For a variant with no payload, supply context (`let item: Boxed<int> = Boxed::Empty`) or write `Boxed::<int>::Empty`. Use `::<T>` whenever inference is ambiguous. Export with `pub fn`, `pub enum` or `pub protocol`, then use `import "./jobs" { get_id }` in the caller. A protocol requires matching field names and types on a top-level struct, which can live in the calling module.

The compiler shares instances by template origin and concrete types, including across import aliases. Templates accept up to 16 type parameters. Each file has a budget of 96 instances and 65,536 expanded tokens. The entire import graph allows 384 instances and 262,144 expanded tokens. Existing schema and function limits still apply. `wings-lsp` refreshes affected import graphs from unsaved buffers and preserves `::<T>` when renaming functions.

## Returning errors

```wings
fn check(value: int) -> Result<int, str> {
  if value < 0 { Result::Err("negative") } else { Result::Ok(value) }
}
fn describe(value: int) -> Result<str, str> => Result::Ok((check(value)?).to_str())
fn parse_label(text: str) -> str? => "id=" + (int::parse(text)?).to_str()
```

In a function or request handler returning `U?`, `value?` unwraps `T?` or returns `null` normally. It commits prior state updates and skips the rest of the body. `Result`, nullable values and `Reply` cannot propagate into each other. Parenthesize `(value?).method()` to propagate before calling a method; `value?.method()` is an optional chain.

`?` evaluates a `Result<T, E>` once. It extracts the `Ok` value of type `T` or returns `Err` from a function or request handler returning `Result<U, E>`. The success types may differ; the error types must match exactly, without optional wrapping. This is a normal return: actor state commits, unlike `fail`. Already submitted effects remain in either case. Silently discarding a `Result` expression statement emits compiler warning `W002` (use `let _ = ...` to ignore explicitly; `wings check --deny-warnings` rejects it in CI and `wings explain W002` describes the rule), `wings-lsp` offers a quick fix that inserts `let _ =`, and hover explains `?` vs `fail()`. Outside a matching return context, write `Result::<int, str>::Ok(value)`.

## Local closures

```wings
fn increase(delta: int) -> int {
  let plus = |value: int| capture(delta: int) -> int { value + delta }
  plus(41)
}
```

`capture` takes a snapshot at the binding. Omit it when no values are needed. In concrete functions and handlers, call a local closure directly or pass it to a synchronous [collection operation](collections.md). Asynchronous [reply handlers](../actors/ask.md) capture their own context.

### Function values

A local closure, with or without a `capture(...)` clause, is also a first-class value whose type is written `fn(T1, T2) -> R`:

```wings
fn apply(f: fn(int) -> int, value: int) -> int => f(value)

fn compute(delta: int, value: int) -> int {
  let inc = |x: int| -> int { x + 1 }
  let add = |x: int| capture(delta: int) -> int { x + delta }
  let alias = add
  apply(inc, value) + apply(add, value) + alias(value)
}
```

Pass a function value to a function parameter, bind and alias it locally, select between values with `if` or `match`, or capture it in another local closure. Captured values are snapshotted when the closure is bound, just like direct calls. Calls through a function value use the same step and stack accounting as direct calls. A closure cannot capture a function value of its own signature; pass it as a function parameter instead. Function values cannot be returned, stored in actor state, structs, enums, lists, maps, optional values or messages, and function types cannot be nested inside another function type. Function type syntax is valid on function parameters and local bindings in concrete functions.

## Open design questions

**TODO: Evaluate these cases before extending the language. No release is scheduled.**

- Returning a closure or storing it in actor state would extend the lifetime of its captures. Specify how to trace and charge that memory within one actor before allowing either use.
- For `protocol` method constraints, identify a generic operation that field constraints and an explicit function parameter cannot express. Method constraints need not imply dynamic dispatch.
- For `?` across different error types, compare an explicit conversion with the existing `match` form. Propagating `Err` must remain a normal return, not a handler failure.
