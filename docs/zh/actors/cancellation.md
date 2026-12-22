---
order: 5
---

# 超时与取消

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `req` / `req?` | 请求能力句柄 | 由 `.ask` 返回，也作为 `on reply` 回调参数，支持幂等 `.cancel()`。允许直接状态字段 `state inflight: req? = null` 用于单在途请求关联；不可跨 Actor 发送，也不能存入结构体、枚举、列表或 Map |

## 成组请求

`examples/request-scope.wings` 用两个 `req?` 跟踪一组子请求。`begin` 拒绝重叠的组，两个请求分别使用相同的超时间隔。任一失败就取消另一个；取消或结束后清空句柄，忽略 ID 不匹配的迟到回复。工作 Actor 独立存活。请求仍按调用点逐个准入：第二次提交被拒绝不会撤回第一次投递。该示例不提供原子批量提交或全局截止时间。

需要可复用的有界 `all` 请求组（约束并发数、待处理上限与全组截止时间）时，可参见 `examples/standard/request_group.wings` 与 `examples/request-group.wings`。该库通过递增 `group_id` 区分提交被拒绝（`RejectedBusy` / `RejectedFull` / `RejectedInvalid`）与收到失败回复、处理取消与完成竞争，并将迟到回复标记为 `Stale`，全程不阻塞 Actor。由于 `req` 句柄不能存入列表或 Map，动态多路请求组在提前失败时无法主动逐个取消全部在途句柄，目前通过 `group_id` 过滤与 `send_after` 全组截止时间收敛；重试、退避与业务去重继续留在包内。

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
