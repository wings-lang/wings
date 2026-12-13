---
order: 2
---

# Multi-actor session

The following example (from [`examples/session-service.wings`](../../examples/session-service.wings)) demonstrates shared `struct` definitions, nullable `pid<Actor>` state, `spawn`, `monitor`, `send_after`, and asynchronous `.ask` reply callbacks:

## Run the example

[Start the service and send HTTP requests](../getting-started/http.md)

> One manager shares one worker and `last_reply` across all session IDs. The ID labels the response; it does not partition state.

## Source

```wings
struct SessionCommand {
  session_id: int,
  prompt: str,
}

struct SessionStatus {
  alive: bool,
  turns: int,
  restarts: int,
  ticks: int,
  last_reply: str,
}

actor SessionWorker {
  state turns = 0
  state parent: pid? = null

  on attach(owner: pid) -> pid {
    parent = owner
    self
  }

  on step(cmd: SessionCommand) -> str {
    if cmd.prompt == "boom" {
      fail("boom")
    }
    turns += 1
    f"s{cmd.session_id}#{turns}:{cmd.prompt}"
  }

  on ping_parent {
    if parent != null {
      self.send_after(5ms, noop)
    }
  }

  on noop {}
}

actor SessionManager {
  state worker: pid<SessionWorker>? = null
  state bound_ok = false
  state turns = 0
  state restarts = 0
  state ticks = 0
  state last_reply = "idle"

  on boot -> bool {
    if worker == null {
      let w = spawn SessionWorker()
      worker = w
      w.monitor(on_worker_down)
      w.ask(attach(self), timeout: 500ms, then: on_attached);
      self.send_after(10ms, heartbeat)
    }
    true
  }

  on heartbeat {
    ticks += 1
  }

  on reply on_attached(id: req, res: Reply<pid>) {
    if let w = worker {
      match res {
        Reply::Ok(who) => {
          if who == w {
            bound_ok = true
            w.tell(ping_parent)
          }
        }
        _ => {}
      }
    }
  }

  on down on_worker_down(dead: pid<SessionWorker>, reason: ExitReason) {
    if let w = worker {
      if dead == w {
        match reason {
          ExitReason::Normal => {}
          _ => {
            restarts += 1
            let next = spawn SessionWorker()
            worker = next
            next.monitor(on_worker_down)
            next.ask(attach(self), timeout: 500ms, then: on_attached);
          }
        }
      }
    }
  }

  on dispatch(cmd: SessionCommand) -> bool {
    if let w = worker {
      w.ask(step(cmd), timeout: 500ms, then: on_step_done);
      true
    } else {
      false
    }
  }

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

  on status -> SessionStatus => SessionStatus {
    alive: worker != null && bound_ok,
    turns,
    restarts,
    ticks,
    last_reply,
  }
}
```
