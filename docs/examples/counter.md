---
order: 1
---

# Counter

Read, increment and reset state in a single actor.

## Run the example

```sh
wings-compile check examples/counter.wings
wings-compile build examples/counter.wings -o target/counter-aot
wings-vm run --trusted target/counter-aot < examples/counter.messages.jsonl
```

The first three replies contain `0`, `3`, then `7`. `reset` and `set` are one-way messages.

## Source

[counter.wings](../../examples/counter.wings)

```wings
actor Counter {
  state count = 0

  on inc(by: int) -> int {
    let next = count + by
    count = next
    next
  }

  on reset {
    count = 0
  }

  on set(value: int) {
    count = value
  }

  on get -> int {
    count
  }

  on confirm -> () {}
}
```
