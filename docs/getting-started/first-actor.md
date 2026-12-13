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

## Build and run

Use the CLI from [Installation](install.md). The output directory must not exist.

```sh
wings-compile check hello.wings
wings-compile build hello.wings -o hello-aot
printf '%s\n' '{"message":"inc","args":[3]}' '{"message":"inc","args":[4]}' | wings-vm run --trusted hello-aot
```

## Read the replies

```json
{"reply":3}
{"reply":7}
```

Both requests run in one process. A new run starts at zero. Use `--trusted` only for native artifacts built from trusted code.
