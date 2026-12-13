---
order: 8
---

# List、Map 与 Bytes

更新操作返回新值。请保留结果，或把结果赋回 `var` 或 `state`。

## 列表与映射

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `[T]` | 不可变持久化泛型链表 | 支持标量、`str`、`bytes`、`struct`、`enum`、`T?` 及嵌套 `[[T]]`，提供 `[a, b, ..tail]`、`.is_empty()`、`.push(v)`、递归列表模式解构（`[]`、`[a, b, ..rest]`）与精确 GC 扫描；支持跨 Actor 消息、回复与 `spawn` 参数递归传输（单值上限 1,024 节点、深度 16、64 KiB 字节；`[int]` 走最多 64 元素的标量快路径） |
| `map<K, V>` | Actor 内不可变持久化映射 | 单值上限 1,024 项 / 64 KiB；键限 `int`、`str`、`pid`/`pid<A>`，值不可为可空类型或含 `req`；支持 `#{ k: v }`、`.len()`、`.contains(k)`、`.get(k) -> V?`、`.set(k, v)`、`.remove(k)` 与快照遍历 `for (k, v) in m`；首版仅限 Actor 内（不可跨 Actor 传输，不支持 `==`/`!=`） |

`xs.push(value)` 等价于 `[value, ..xs]`，返回以 `value` 为首项的新列表，不修改 `xs`。例如，若 `xs` 是 `[1, 2]`，则 `xs.push(3)` 返回 `[3, 1, 2]`。要更新 `var` 绑定，写 `xs = [3, ..xs]`。

```wings
actor Visits {
  state counts: map<int, int> = #{}
  on visit(id: int) -> int {
    let next = (counts.get(id) ?? 0) + 1
    counts = counts.set(id, next)
    next
  }
}
```

## 字节缓冲区

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `bytes` | 不可变字节序列 | 单值 `0..=64 KiB`，支持 `b"..."`、`bytes::fill(len, byte)`、`.len()`、`.at(i)`、`.set(i, byte)`、`.slice(start, len)`、`bytes + bytes`，以及大端 `.i64_at(offset)` / `.set_i64(offset, value)` |

`bytes::fill(8, 0).set_i64(0, 42).i64_at(0)` 的结果是 `42`。
