---
order: 7
---

# Struct 与 Enum

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `struct` | 顶层共享或 Actor 内具名不可变记录 | 名义类型等价；每 Actor 最多 32 种 schema、每种最多 8 个字段；支持具名构造与 `Struct { field: v, ..base }` 更新 |
| `enum` | 代数数据类型（单元、元组、具名变体） | 名义标签联合体，支持精确 GC 根追踪；通过 `Enum::Variant(...)` 构造并用 `match` 穷尽解构 |

## 更新记录

```wings
struct Point { x: int, y: int }
fn move_x(point: Point, x: int) -> Point => Point { x, ..point }
```

`Point { x, y, ..base }` 读取当前作用域的 `x`、`y` 绑定，其余字段沿用 `base`。

## 表示多种状态

```wings
enum WorkerState {
  Idle,
  Busy(started_at: int),
  Crashed(reason: ExitReason),
}
```

GC 按变体追踪引用字段。使用[模式匹配](patterns.md)处理不同状态。
