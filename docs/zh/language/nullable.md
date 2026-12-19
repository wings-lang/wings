---
order: 9
---

# 可空类型

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `T?` | 通用可空类型 | 可包装任意值类型（含 `pid<Actor>?`、`int?`、`str?`、结构体、枚举）；接受 `null`，支持 `if let x = opt`、`match` 与短路 `opt ?? fallback` |

`?.` 只在接收者非空时访问字段或调用方法。接收者只求值一次；遇到 `null` 时也不求值方法参数。若结果本身可空，不再嵌套一层。例如 `json::parse(text)?.get("port")?.as_int() ?? 8080` 在输入非法、字段缺失或值不是整数时都返回 `8080`。

## 选择默认值

```wings
fn label(name: str?) -> str => name ?? "guest"
```

仅当左侧为 `null` 时才求值 `??` 右侧。要提前返回，可写 `let target = worker else { return false }`。非空 PID 指向的 Actor 仍可能已经退出。

[PID 生命周期](../actors/pid.md)
