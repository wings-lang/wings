---
order: 6
---

# 模式匹配

`match value { pattern => expr, ... }` 支持整数、布尔、字符串字面量（浮点字面量不可用——`float` 匹配使用绑定或 `_` 配合布尔守卫）、嵌套 `enum` 变体解构（`Outer::Wrap(Inner::Val(0))` / `Enum::Var(field: pat)`）、可空 `T?`（`null` 与绑定）、递归列表模式（`[]`、`[a, b, ..rest]`、`[a]`）、或模式（`A(x) | B(x)`）、纯布尔守卫（`pat if cond => ...`），以及兜底模式 `_`。匹配必须在不依赖带守卫分支的前提下覆盖所有输入；`bool`、`enum`（含按变体聚合的嵌套模式）、`T?` 与列表均可在无 `_` 时实现穷尽，不可达分支会报错。`if let <pattern> = expr { ... }` 支持任意模式（包括 `T?`、枚举、列表与或模式），`opt ?? fallback` 提供短路空值合并。

## 匹配字节帧

```wings
fn read_id(frame: bytes) -> int {
  let <<4, id:i64be, _:bytes>> = frame else { return -1 }
  id
}
```

首字节必须是 `4`，长度不足或标记不符都走 `else`。不带末尾 `:bytes` 时，帧长必须完全匹配。`:bytes` 只能出现在模式末尾，匹配余下的全部字节，可以为空。在 `match` 中需提供兜底分支。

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
