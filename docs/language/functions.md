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

## Type arguments and field constraints

```wings
protocol HasId { id: int }
struct Job { id: int, label: str }
enum Boxed<T> { Value(T), Empty }
fn get_id<T: HasId>(item: T) -> int => item.id
fn wrap(job: Job) -> Boxed<int> => Boxed::<int>::Value(get_id::<Job>(job))
```

Declare templates at file scope. Use `::<T>` on calls, constructors and patterns. The compiler checks concrete instances on use. A protocol requires matching field names and types on a top-level struct in the same file. Templates accept up to eight type parameters. Each file has a budget of 96 instances and 65,536 expanded tokens, subject to the existing schema and function limits. Export concrete wrappers across modules.

## Returning errors

```wings
fn check(value: int) -> Result<int, str> {
  if value < 0 { Result::Err("negative") } else { Result::Ok(value) }
}
fn increment(value: int) -> Result<int, str> => Result::Ok(check(value)? + 1)
```

`?` evaluates its operand once. It extracts `Ok` or returns `Err` from the enclosing function or request handler with the same `Result<T, E>` type. This is a normal return: actor state commits, unlike `fail`. Already submitted effects remain in either case. Outside a matching return context, write `Result::<int, str>::Ok(value)`.

## Local closures

```wings
fn increase(delta: int) -> int {
  let plus = |value: int| capture(delta: int) -> int { value + delta }
  plus(41)
}
```

`capture` takes a snapshot at the binding. Omit it when no values are needed. Closures are local calls in concrete functions or handlers. They cannot be returned, stored or passed as values. Asynchronous [reply handlers](../actors/ask.md) capture their own context.
