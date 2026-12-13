---
order: 4
---

# 请求与回复 ask

`ask` 返回请求句柄。在 Worker 处理请求期间，发送方可继续处理其他消息。

## 发出请求

`on msg(args...) -> ReplyType { ... }`（含 `-> ()`）接收请求并返回回复，也可通过 `on msg -> T => expr` 简写。

```wings
worker.ask(step(cmd), timeout: 500ms, then: on_step_done);
```

## 处理所有结果

```wings
on reply on_step_done(id: req, res: Reply<str>) {
  match res {
    Reply::Ok(text) => {
      turns += 1
      last_reply = text
    }
    Reply::Timeout => { last_reply = "err:timeout" }
    Reply::Cancelled => { last_reply = "err:cancelled" }
    Reply::Dead => { last_reply = "err:dead" }
    Reply::Failed(_) => { last_reply = "err:failed" }
  }
}
```

## 给回调传递上下文

用 `then: step_done(cmd.session_id)` 在发出请求时捕获 ID，回调接收 `(id: req, session_id: int, res: Reply<str>)`。参见[完整示例](../examples/session-single-inflight.md)。

> 提交被拒绝（如目标邮箱已满）会在调用点触发受管失败，不会触发完成回调。超时不会撤回已经投递的消息。

[超时与取消](cancellation.md)
