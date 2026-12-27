---
order: 3
---

# Your first actor

Save the following as `hello.wings`. Each `inc` request updates one actor and returns its new count.

```wings
actor Counter {
  state count = 0

  on inc(by: int) -> int {
    count += by
    count
  }
}
```

## How it works

- `actor Counter` defines an isolated unit of state and behavior. The runtime guarantees at most one worker runs this actor at a time, so you never need locks or mutexes to protect `count`.
- `state count = 0` declares actor-owned state. Its type (`int`) is inferred from `0`, and changes persist across messages for the lifetime of that actor instance.
- `on inc(by: int) -> int` declares a message handler. The last expression without a trailing `;` (`count`) is returned as the reply.

## Run it quickly

Use the CLI from [Installation](install.md). `wings run` checks, compiles, and launches the matching `wings-runtime` in one step:

```sh
printf '%s\n' '{"message":"inc","args":[3]}' '{"message":"inc","args":[4]}' | wings run hello.wings
```

## Build and run step by step

To inspect the compiled native module separately, run `check`, `build`, and `wings-runtime run` yourself. The output directory must not exist.

```sh
wings check hello.wings
wings build hello.wings -o hello-native
printf '%s\n' '{"message":"inc","args":[3]}' '{"message":"inc","args":[4]}' | wings-runtime run --trusted hello-native
```

## Read the replies

```json
{"reply":3}
{"reply":7}
```

Both requests run in one process, so the second `inc(4)` sees `count == 3` and returns `7`. A fresh run starts at zero. Use `--trusted` only for native artifacts built from trusted code.

## Try adding more handlers

Add a read handler and a one-way reset handler (with no return type). Mark handlers `pub on` when you want to expose them over HTTP or TCP with `wings-runtime serve`:

```wings
actor Counter {
  state count = 0

  pub on inc(by: int) -> int {
    count += by
    count
  }

  pub on get() -> int => count

  pub on reset {
    count = 0;
  }
}
```

- `=> expr` is shorthand for a single-expression handler body.
- A handler without `-> T` returns `()` (one-way) and requires `;` on its final statement.

## Next steps

- Learn core expressions and types in [Basic syntax](../language/syntax.md).
- Organize modules and tests in [Create a project](project.md).
- Expose actors over HTTP in [Start an HTTP service](http.md).
