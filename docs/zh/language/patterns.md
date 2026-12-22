---
order: 6
---

# 模式匹配

`match value { pattern => expr, ... }` 支持整数、布尔、字符串字面量（浮点字面量不可用——`float` 匹配使用绑定或 `_` 配合布尔守卫）、整数范围模式（`a..b`、`a..=b`、`..b`、`..=b`、`a..`，支持负数端点和 `UPPER_SNAKE_CASE` 顶层 `int` 常量，空区间或完全被覆盖的分支会报错）、`UPPER_SNAKE_CASE` 整数/布尔常量、递归元组 `(p1, p2)` 与结构体 `Point { x, y: 0, .. }` 模式、嵌套 `enum` 变体解构（`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`）、可空 `T?`（`null` 与绑定）、递归列表模式（`[]`、`[a, b, ..rest]`、`[a]`）、或模式（`A(x) | B(x)`）、纯布尔守卫（`pat if cond => ...`），以及兜底模式 `_`。在模式中，`_` 表示忽略，`snake_case` 表示新绑定，`UPPER_SNAKE_CASE`（仅含大写 ASCII 字母、数字和下划线且至少含一个字母）始终解析为可见的 `int` 或 `bool` 常量（未定义名称直接报错而不会变成新绑定，拒绝 `float` 常量）。裸 `PascalCase` 或混合大小写标识符（如 `Text`、`frameId`）会被拒绝，避免漏写 `Enum::` 前缀时悄然变成绑定。常量按值参与穷尽性与不可达检查，且跨模块 `import ... as` 别名须保持 `UPPER_SNAKE_CASE`。匹配必须在不依赖带守卫分支的前提下覆盖所有输入；`bool`、`int`（区间全覆盖）、元组、结构体、`enum`（含按变体聚合的嵌套模式）、`T?` 与列表均可在无 `_` 时实现穷尽，缺失分支诊断会指出具体未覆盖的组合（如 `(Phase::Ready, Event::Open)`），不可达分支会报错。`if let <pattern> = expr { ... }` 支持任意模式（包括 `T?`、枚举、列表与或模式），`opt ?? fallback` 提供短路空值合并。

## 匹配字节帧

```wings
fn read_id(frame: bytes) -> int {
  let <<4:u8, id:i64be, _:bytes>> = frame else { return -1 }
  id
}

fn route(raw: bytes) -> bytes? {
  match raw {
    <<b"GET /events ", rest:bytes>> => rest
    _ => null
  }
}

fn decode_body(buf: bytes) -> bytes? {
  let <<len:u32be, _:u8, body:bytes(len), _:bytes>> = buf else { return null }
  body
}
```

整数段必须显式标注宽度：`u8`、`u16be`、`u16le`、`u32be`、`u32le` 或 `i64be`。`UPPER_SNAKE_CASE` 整数常量段（如 `VERSION:u8`）按常量值匹配并在编译期检查范围。协议枚举段（如 `op:Opcode`）按枚举声明的线缆表示解码，无需重复标注宽度；遇到未知线缆值时模式不匹配（走 `else` 或后续分支），不会触发故障。固定字节字面量 `b"..."` 作为定长段直接逐字节匹配，不加 `:bytes`。`:bytes(n)` 精确读取 `n` 字节，其中 `n` 为非负整数常量或同一模式左侧已绑定的整数；当 `n < 0` 或 `n` 超过剩余字节数时模式不匹配，不会按外部声明的长度预分配。无长度的 `:bytes` 只能出现在模式末尾，匹配余下的全部字节（可以为空）；省略尾段时，帧长必须完全匹配。在 `match` 中需提供兜底分支。

## 解构列表

```wings
fn first_or_zero(values: [int]) -> int {
  match values {
    [first, .._] => first
    [] => 0
  }
}
```

空列表分支保证匹配穷尽。匹配枚举时，应列出全部变体或用最后一个通配符分支兜底。

[结构体与枚举](records.md)
