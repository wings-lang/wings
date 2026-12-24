---
order: 5
---

# 条件与循环

当两个分支都返回值时，可将 `if` 用作表达式。若终止条件取决于上一步结果，可使用 `while`。

```wings
fn positive_sum(values: [int]) -> int {
  var total = 0
  for value in values {
    if value <= 0 { continue }
    total += value
  }
  total
}
```

## 条件绑定

```wings
if let user = users[id] && user.active && let score = user.score {
  return score
}
while let [head, ..tail] = rest && head >= 0 {
  rest = tail
  total += head
}
```

从 `let` 开始，用 `&&` 连接最多 16 个条件。各条件从左到右求值一次，模式不匹配或条件为假就进入 `else` 或退出循环。绑定仅在后续条件和成功分支可见。值内部的 `&&` 需加括号。`while let` 每轮结束和 `continue` 后都重新判断，保留循环抢占点。完整例子见 `examples/condition-chains.wings`。

## 遍历

`for item in items { ... }` 遍历不可变泛型列表 `[T]` 且不分配迭代器，`for (k, v) in entries { ... }` 遍历进入循环时的 `map<K, V>` 快照（不保证顺序），`start..end` / `start..=end` 遍历左闭右开与闭区间整数范围；均保留循环 safepoint。

## 提前退出

`return expr` 通过正常提交路径退出当前 `fn` 或 handler（裸 `return` 后换行表示返回 `()`，跨行返回值写成 `return ( ... )`）。循环内支持 `break` 跳出最内层循环、`continue` 进入下一轮（区间与列表游标均安全推进并经过 safepoint）。在循环前写 `'name:` 可为其添加标签；`break 'name` 和 `continue 'name` 可指定目标循环，包括从嵌套循环跳出。标签在其外层循环内必须唯一。`let <pattern> = expr else { ... }` 同样复用 `&&` 条件绑定链（如 `let current = inflight && current == id else { return }`），从左到右短路求值；即使首个绑定总能成功，后续条件失败也会进入 `else`，且 `else` 块必须在所有路径上发散（`return`、`break`、`continue` 或 `fail`）。
