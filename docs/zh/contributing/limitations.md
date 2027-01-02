---
order: 5
---

# 已知限制

`0.0.x` 不承诺向后兼容。更换版本时需重新编译可信源码。

## 语言限制

| 特性 | 当前限制 |
|---|---|
| [记录](../language/records.md)与[状态](../language/state.md) | 结构体与 Actor 状态各最多 32 个字段，枚举变体最多 31 个载荷字段，元组包含 2 到 16 个元素。 |
| [泛型](../language/functions.md) | 每个模板最多 16 个类型参数，单文件最多 96 个实例，整个导入图最多 384 个实例。跨模块泛型需要显式类型实参。`protocol` 只检查字段，不检查方法。 |
| [函数值](../language/functions.md) | 局部闭包可以捕获值并在同一 Actor 内传递，但不能捕获与自身签名相同的函数值。函数值不能返回、存储或跨 Actor 发送。 |
| [错误传播](../language/functions.md) | 对 `Result<T, E>` 使用 `?` 时，外层返回类型的错误类型必须同为 `E`。需要转换时用 `match` 显式处理。 |
| [Map](../language/collections.md) | 值不可为可空类型，不支持 `==` 或 `!=`，遍历顺序不保证。 |
| [请求句柄](../actors/cancellation.md) | `req` 可存入 Actor 本地列表或作为 Map 的值，不能存入结构体、枚举或元组，也不能跨 Actor 传递。 |
| [服务契约](../actors/pid.md) | `pid<Service>` 支持构造参数注入、Actor 状态、构造参数转交、可空 `pid<Service>?`、Actor 本地 `struct` 字段、`map<K, pid<Service>>` 值及契约消息的 `.tell`/`.ask`；暂不支持两个 `pid<Service>` 间的 `==`/`!=`、作为 Map 键、列表/元组/枚举，以及跨 Actor 消息参数或回复传递。 |

## 应用边界

- 监督器重启实例，不恢复业务数据。默认 HTTP 健康检查不反映业务就绪状态。
- `hostcall` 在 worker 上执行，不可直接运行阻塞 I/O。

## 测量边界

短窗口 CI 不能替代独占裸金属长稳验收。系统动态装载器元数据只按整进程计量，不做租户拆分。

[容量限制](../applications/limits.md) · [评测方法](../benchmarks/method.md) · [路线图](../roadmap.md)
