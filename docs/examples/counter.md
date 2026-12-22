---
order: 1
---

# Counter

Read, increment and reset state in a single actor.

## Run the example

```sh
wings check examples/counter.wings
wings build examples/counter.wings -o target/counter-native
wings-runtime run --trusted target/counter-native < examples/counter.messages.jsonl
```

The first three replies contain `0`, `3`, then `7`. `reset` and `set` are one-way messages.

## Source

[counter.wings](../../examples/counter.wings)

```wings
actor Counter {
  state count = 0

  pub on inc(by: int) -> int {
    let next = count + by
    count = next
    next
  }

  pub on reset {
    count = 0
  }

  pub on set(value: int) {
    count = value
  }

  pub on get -> int {
    count
  }

  pub on confirm -> () {}
}
```
