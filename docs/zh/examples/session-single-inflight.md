---
order: 3
---

# 单在途请求与取消

以下可执行示例（源自 [`examples/session-single-inflight.wings`](../../../examples/session-single-inflight.wings)）组合了 `pub const`、参数化 `spawn`、`req?` 状态、`let ... else`、回调上下文 `then: step_done(cmd.session_id)`、幂等 `.cancel()` 与 `on down`：

## 运行示例

```sh
wings-compile build-app examples/session-single-inflight.wings -o target/one-request
wings-vm serve --trusted target/one-request <<'JSON'
{"message":"boot","args":[]}
{"message":"dispatch","args":[{"session_id":42,"prompt":"hello"}]}
{"message":"cancel_inflight","args":[]}
{"message":"status","args":[]}
JSON
```

完成可能先于取消。处理回复前要校验 ID，不能根据 `cancel_requested` 断定 Worker 未执行。

## 源码

```wings
pub const STEP_TIMEOUT = 500ms

pub struct SessionCommand {
  session_id: int,
  prompt: str,
}

pub actor SessionWorker(owner: pid<SessionManager>) {
  state parent = owner
  state turns = 0

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" { fail("boom requested") }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }
}

pub actor SessionManager {
  state worker: pid<SessionWorker>? = null
  state inflight: req? = null
  state last_reply = "idle"

  on boot -> bool {
    if worker != null { return false }
    let child = spawn SessionWorker(self)
    child.monitor(worker_down)
    worker = child
    true
  }

  on dispatch(cmd: SessionCommand) -> bool {
    let target = worker else { return false }
    if inflight != null { return false }
    inflight = target.ask(
      step(cmd),
      timeout: STEP_TIMEOUT,
      then: step_done(cmd.session_id)
    )
    true
  }

  on cancel_inflight {
    let pending = inflight else { return }
    pending.cancel()
    inflight = null
    last_reply = "cancel_requested"
  }

  on reply step_done(id: req, session_id: int, res: Reply<str>) {
    let current = inflight else { return }
    if id != current { return }
    inflight = null
    last_reply = match res {
      Reply::Ok(text) => f"[{session_id}] {text}"
      Reply::Timeout => "err:timeout"
      Reply::Cancelled => "err:cancelled"
      Reply::Dead => "err:dead"
      Reply::Failed(_) => "err:failed"
    }
  }

  on down worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    let current = worker else { return }
    if dead != current { return }
    worker = null
    inflight = null
    if let ExitReason::Normal = reason { return }
    last_reply = "err:worker_down"
  }

  on status -> str => last_reply
}
```
