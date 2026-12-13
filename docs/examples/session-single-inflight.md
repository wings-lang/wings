---
order: 3
---

# One pending request

A runnable multi-actor example combining `pub const`, parameterized `spawn`, `req?` state, `let ... else`, reply context `then: step_done(cmd.session_id)`, idempotent `.cancel()`, and `on down` (see [`examples/session-single-inflight.wings`](../../examples/session-single-inflight.wings)):

## Run the example

```sh
wings-compile build-app examples/session-single-inflight.wings -o target/one-request
wings-vm serve --trusted target/one-request <<'JSON'
{"message":"boot","args":[]}
{"message":"dispatch","args":[{"session_id":42,"prompt":"hello"}]}
{"message":"cancel_inflight","args":[]}
{"message":"status","args":[]}
JSON
```

Completion can beat cancellation. Compare the ID before accepting a reply, and do not infer from `cancel_requested` that the worker did no work.

## Source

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
