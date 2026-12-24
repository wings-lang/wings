---
order: 7
---

# Struct 与 Enum

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `struct` | 顶层共享或 Actor 内具名不可变记录 | 名义类型等价；每 Actor 最多 32 种 schema、每种最多 16 个字段；支持具名构造与 `Struct { field: v, ..base }` 更新 |
| `enum` | 代数数据类型（单元、元组、具名变体） | 名义标签联合体，支持精确 GC 根追踪；通过 `Enum::Variant(...)` 构造并用 `match` 穷尽解构 |

## 更新记录

```wings
struct Point { x: int, y: int }
fn move_x(point: Point, x: int) -> Point => Point { x, ..point }
```

`Point { x, y, ..base }` 读取当前作用域的 `x`、`y` 绑定，其余字段沿用 `base`。

## 解构元组与记录

```wings
fn locate(point: Point) -> (Point, str) => (point, "home")
fn coordinate(point: Point) -> int {
  let (position, label) = locate(point)
  let Point { x, y: offset } = position
  x + offset + label.len()
}
```

元组包含 2 到 16 个元素，元素类型与顺序共同决定元组类型。解构元组时绑定数必须与元素数一致。解构记录时可按名称选取部分字段，冒号后是新的绑定名。每条解构语句只求值一次右侧表达式。

## 表示多种状态

```wings
enum WorkerState {
  Idle,
  Busy(started_at: int),
  Crashed(reason: ExitReason),
}
```

GC 按变体追踪引用字段。使用[模式匹配](patterns.md)处理不同状态。

## 协议枚举

```wings
enum Opcode: u8 {
  Text = 1,
  Close = 8,
  Ping = 9,
}
```

协议枚举在声明处指定显式线缆表示（`u8`、`u16be`、`u16le`、`u32be`、`u32le` 或 `i64be`）。所有变体必须为无载荷单元变体，且各自显式指定范围内的唯一整数值。协议枚举不提供与 `int` 的隐式互转，直接通过字节帧（`<<b"WG", op:Opcode>>` / `let <<b"WG", op:Opcode>> = frame else { ... }`）编解码，或在 `match` 中按变体穷尽匹配。
