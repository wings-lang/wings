---
order: 4
---

# 请求与回复 ask

`ask` 返回请求句柄。在 Worker 处理请求期间，发送方可继续处理其他消息。

普通 `ask` 提交失败会使当前处理器受管失败。需要自行处理拒绝时用 `try_ask`：只有 `Submit::Ok(req)` 会产生完成回调。受理后的 `Reply::Timeout` 或取消不撤销已投递的写入。

先匹配 `Submit`，再记录在途请求。[提交示例](../../../examples/try-submit.wings)用 `let _ =` 明确忽略一次尽力而为的停止通知。如果需要靠回调释放槽位，就不能丢弃受理结果。[Agent](../examples/agent.md)把日志状态迁移与 I/O 分开，统一执行追加动作，确认失败时显式转成 `unavailable`。Rooms 满员则返回 `full`，成员表不变。两者的恢复策略不同，不做隐式错误转换，也不对显式丢弃的结果统一告警。

请求处理器可以返回 `defer_reply()` 得到的 `ReplyTo<T>`。单在途服务应拒绝重叠请求；多在途服务按请求 ID 有界关联。`handle.reply(value)` 返回 `true` 表示消费了句柄，不保证调用方收到结果。重复、失效或超时清理后的句柄返回 `false`。持有者正常退出、崩溃或取得句柄后处理失败时，未决请求按 `Failed` 处理，已超时或取消的结果不变。每个句柄占用持有者的请求和字节额度，总数受调度器请求容量限制。

## 发出请求

`on msg(args...) -> ReplyType { ... }`（含 `-> ()`）接收请求并返回回复，也可通过 `on msg -> T => expr` 简写。

```wings
worker.ask(step(cmd), timeout: 500ms, then: on_step_done);
```

## 处理所有结果

用 `then { ... }` 直接匹配 `Reply<T>`，无需声明请求 ID。编译器从目标消息推导 `T` 并检查穷尽性。该块作为独立处理器运行，读取回复送达时的 Actor 状态，不捕获调用方局部变量。需要取消时可绑定 `ask` 的返回值。回调需要请求 ID 或显式上下文时使用 `then:`。

结果边界：
- 提交时目标已失效：`try_ask` 返回拒绝，普通 `ask` 在调用点受管失败，不触发完成回调。
- 请求已受理，目标在开始处理前退出：产生 `Reply::Dead`。
- 目标处理器执行失败：产生 `Reply::Failed`。
- 已取得 `defer_reply()` 句柄后持有者退出或处理失败：产生 `Reply::Failed`。
- 已成为 `Reply::Ok`、`Reply::Timeout` 或 `Reply::Cancelled` 终态的请求保留原结果，不重复回调。

```wings
let pending = worker.ask(step(cmd), timeout: 500ms) then {
  Reply::Ok(text) => { last_reply = text }
  Reply::Timeout => { last_reply = "timeout" }
  Reply::Cancelled => { last_reply = "cancelled" }
  Reply::Dead => { last_reply = "target exited" }
  Reply::Failed(_) => { last_reply = "execution failed" }
}
```

也可以用具名处理器表达同样的结果：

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

内联 `then:` 块会编译成单独的 `on reply` 处理器。首个参数是请求 ID，末个参数是回复。中间参数在提交时捕获同名变量的值。调用方继续执行，回调收到消息时读取当时的 Actor 状态。`hostcall_async` 也支持这种写法，回复类型为 `Reply<bytes>`。

```wings
let pending = worker.ask(step(cmd), timeout: 500ms, then: |id: req, session: int, res: Reply<str>| {
  if let Reply::Ok(text) = res { last_reply = text }
})
```

用 `then: step_done(cmd.session_id)` 在发出请求时捕获 ID，回调接收 `(id: req, session_id: int, res: Reply<str>)`。参见[完整示例](../examples/session-single-inflight.md)。

> 提交被拒绝（如目标邮箱已满）会在调用点触发受管失败，不会触发完成回调。超时不会撤回已经投递的消息。

## 按目标限制在途请求

`examples/ask-window.wings` 为每个目标单独维护 `ask_window(initial, ceiling)`。发送前调用 `try_admit(window, remaining, service)`，传入剩余时间与单次服务耗时估计值，单位均为毫秒。窗口已满或时间不足以覆盖在途请求和本次请求时返回 `null`。提交请求成功后才保存新窗口。

每次完成调用一次 `finish_ask(window, success)`。连续成功一个窗口后上限加一，最多到 `ceiling`；超时或其他失败回复使上限减半，最低为一。这是可选的 Wings 策略，不是调度器限制。超时的工作仍可能在目标端执行。

[超时与取消](cancellation.md)
