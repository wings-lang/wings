---
order: 3
---

# 变量与状态

`let` 绑定不再赋值的局部变量，`var` 允许在块内重新赋值，`state` 让 Actor 在两次消息之间保留状态。

```wings
actor Score {
  state points = 0
  on award(base: int, bonus: bool) -> int {
    let previous = points
    var delta = base
    if bonus { delta += 1 }
    points = previous + delta
    points
  }
}
```

## 何时提交

每个 `actor` 最多声明 16 个状态字段（支持从初始表达式推导类型）。handler 执行期间对状态变量的赋值只更新候选状态；**只有 handler 正常返回时才原子提交状态与回复**，算术错误、配额耗尽或预算超时均保留旧状态。

[错误与副作用](../actors/errors.md)
