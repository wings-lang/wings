---
order: 8
---

# List、Map 与 Bytes

更新操作返回新值。请保留结果，或把结果赋回 `var` 或 `state`。

## 列表与映射

`[for value in [1, 2, 3] if value > 1 => value * 2: int]` 生成 `[4, 6]`。过滤条件可省略，冒号后指定结果元素类型。输入只求值一次，按顺序执行映射，先构造临时逆序列表再恢复输出顺序。

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `[T]` | 不可变持久化泛型链表 | 支持标量、`str`、`bytes`、`struct`、`enum`、`T?` 及嵌套 `[[T]]`，提供 `[a, b, ..tail]`、`.is_empty()`、递归列表模式解构（`[]`、`[a, b, ..rest]`）与精确 GC 扫描；支持跨 Actor 消息、回复与 `spawn` 参数递归传输（单值上限 1,024 节点、深度 16、64 KiB 字节；`[int]` 走最多 64 元素的标量快路径） |
| `map<K, V>` | Actor 内不可变持久化映射 | 单值上限 1,024 项 / 64 KiB；键限 `int`、`str`、`pid`/`pid<A>`，值不可为可空类型或含 `req`；支持 `#{ k: v }`、`.len()`、`.contains(k)`、`.get(k) -> V?`、`.set(k, v)`、`.remove(k)` 与快照遍历 `for (k, v) in m`；首版仅限 Actor 内（不可跨 Actor 传输，不支持 `==`/`!=`） |

`[value, ..xs]` 创建一个新列表，首项是 `value`，尾部共享原列表 `xs`。若 `xs` 是 `[1, 2]`，执行 `let ys = [3, ..xs]` 后，`ys` 是 `[3, 1, 2]`，`xs` 仍是 `[1, 2]`。若用 `var` 声明了 `xs`，可以写 `xs = [3, ..xs]` 将它重新绑定到新列表。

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

`let frame = <<4, id:i64be, payload:bytes>>` 把最多 16 段数据写入一个缓冲区。默认段类型 `u8` 接受 `0..=255` 的 `int`；`i64be` 用 8 字节大端序写入有符号整数，`bytes` 复制字节序列。整帧不能超过 64 KiB。用 `for byte in frame` 顺序读取整数，或用[帧模式](patterns.md)提取字段。
