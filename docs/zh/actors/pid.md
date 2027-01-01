---
order: 1
---

# Actor 与 PID

同一时刻至多一个 worker 执行某个 Actor。类型化列表回复在投递期间保留原始不可变存储及配额，接收方在自己的堆内重建引用。Actor 之间不共享可变堆指针。

## 身份与类型

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `pid` / `pid<Actor>` | 非空无类型 / 静态类型化进程引用 | 默认非空（可空句柄显式写 `pid<Actor>?`）；支持 `==` / `!=`；裸 `pid` 可存储、比较与监控，但不可作为消息目标 |
| `pid<Service>` | 非空闭世界服务契约句柄 | 在 `spawn` 构造注入处接受声明了 `impl Service` 的具体 `pid<Actor>`；仅允许通过 `.tell` / `.ask` 调用契约消息；单候选调用点直接派发，多候选调用点按编译期实现标记分支 |

pid 的 `==` / `!=` 判等对称：两个操作数类型须在任一方向上兼容（类型相同、`null` 对任意 `pid?`、类型化 pid 对裸 `pid`）；分属不同 Actor 的 pid 不可比较。

## 服务契约

使用顶层上下文关键字 `service` 声明消息契约（无方法体的 `pub on` 签名），具体 Actor 通过 `actor Name impl Service` 显式实现：

```wings
pub service UserStore {
  pub on put(key: str, value: str) -> bool
  pub on get(key: str) -> str
}

actor MemoryStore impl UserStore {
  pub on put(key: str, value: str) -> bool { ... }
  pub on get(key: str) -> str { ... }
}

actor UserService(store: pid<UserStore>) {
  state store_pid = store
  ...
}
```

跨模块通过 `pub service` 与 `import` 按解析后的声明身份匹配契约，不按名称字符串或隐式结构匹配。`pid<Service>` 支持作为 Actor 构造参数、Actor 状态、同契约构造参数转交、可空 `pid<Service>?`（含 `null`、`== null`/`!= null`、`if let`、`let ... else`、`??`）、Actor 本地 `struct` 字段、`map<K, pid<Service>>` 的值以及 `.tell` / `.ask` 调用目标；暂不支持两个 `pid<Service>` 间的 `==` / `!=` 比较、作为 Map 键、放入列表/元组/枚举，或作为跨 Actor 消息参数与回复传递。

## 有效期

PID 标识某一次创建的实例，不是业务 ID。重启后旧 PID 失效，通过 [monitor](monitor.md) 订阅退出通知。
