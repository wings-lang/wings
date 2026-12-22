---
order: 1
---

# 计数器

在一个 Actor 内读取、累加和重置状态。

## 运行示例

```sh
wings check examples/counter.wings
wings build examples/counter.wings -o target/counter-native
wings-runtime run --trusted target/counter-native < examples/counter.messages.jsonl
```

前三个回复依次为 `0`、`3`、`7`。`reset` 和 `set` 是单向消息。

## 源码

[counter.wings](../../../examples/counter.wings)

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
