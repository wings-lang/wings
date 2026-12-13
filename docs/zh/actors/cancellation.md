---
order: 5
---

# 超时与取消

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `req` / `req?` | 请求能力句柄 | 由 `.ask` 返回，也作为 `on reply` 回调参数，支持幂等 `.cancel()`。允许直接状态字段 `state inflight: req? = null` 用于单在途请求关联；不可跨 Actor 发送，也不能存入结构体、枚举、列表或 Map |

## 取消在途请求

```wings
on cancel_inflight {
  let pending = inflight else { return }
  pending.cancel()
  inflight = null
  last_reply = "cancel_requested"
}
```

取消、完成和超时可能竞争。更新状态前，应核对回调 ID 是否仍是当前请求。[示例中的 Manager](../examples/session-single-inflight.md) 清空 `inflight` 后会忽略迟到的回调。

> 取消和超时都不会撤回已投递的消息。重试时使用独立的业务 ID 去重。
