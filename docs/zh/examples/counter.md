---
order: 1
---

# 计数器

在一个 Actor 内读取、累加和重置状态。

## 运行示例

```sh
wings-compile check examples/counter.wings
wings-compile build examples/counter.wings -o target/counter-aot
wings-vm run --trusted target/counter-aot < examples/counter.messages.jsonl
```

前三个回复依次为 `0`、`3`、`7`。`reset` 和 `set` 是单向消息。

## 源码

[counter.wings](../../../examples/counter.wings)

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
