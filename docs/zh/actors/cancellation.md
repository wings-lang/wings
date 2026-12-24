---
order: 5
---

# 超时与取消

| 类型 | 说明 | 边界约束 |
|---|---|---|
| `req` / `req?` | 请求能力句柄 | 由 `.ask` 返回，也作为 `on reply` 回调参数，支持幂等 `.cancel()`。允许直接状态字段 `state inflight: req? = null` 用于单在途请求关联。Actor 本地句柄也可存入列表与 Map 值，包括 `state pending: map<int, req> = #{}` 这类状态字段；`req` 不可跨 Actor 发送，也不能存入结构体、枚举或元组 |

## 成组请求

`examples/request-scope.wings` 用两个 `req?` 跟踪一组子请求。`begin` 拒绝重叠的组，两个请求分别使用相同的超时间隔。任一失败就取消另一个；取消或结束后清空句柄，忽略 ID 不匹配的迟到回复。工作 Actor 独立存活。请求仍按调用点逐个准入：第二次提交被拒绝不会撤回第一次投递。该示例不提供原子批量提交或全局截止时间。

需要可复用的有界 `all` 请求组（约束并发数、待处理上限与全组截止时间）时，可参见 `examples/standard/request_group.wings` 与 `examples/request-group.wings`。该库通过递增 `group_id` 区分提交被拒绝（`RejectedBusy` / `RejectedFull` / `RejectedInvalid`）与收到失败回复、处理取消与完成竞争，并将迟到回复标记为 `Stale`，全程不阻塞 Actor。`empty_handles`、`track_handle`、`release_handle` 与 `handle_count` 管理按槽位索引的 `map<int, req>`，处理器可在提前失败、显式取消或全组截止时主动取消全部剩余在途句柄。`examples/request-handles.wings` 直接演示同样的动态句柄 Map 与列表；取消属于副作用，因此只能留在处理器中，库函数不执行取消。重试、退避与业务去重继续留在应用或包内。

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
