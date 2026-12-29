use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Project(PathBuf);

impl Project {
    fn new(name: &str, manifest: serde_json::Value, source: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-reply-dead-failed-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("wings.json"), manifest.to_string()).unwrap();
        fs::write(path.join("main.wings"), source).unwrap();
        Self(path)
    }

    fn run_wings(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wings"))
            .current_dir(&self.0)
            .args(args)
            .env("WINGS_CACHE_DIR", self.0.join("cache"))
            .output()
            .unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reply_dead_and_failed_boundaries_hold_for_scalar_record_inline_and_named_callbacks() {
    let src = r#"
struct Boxed {
  val: int,
}

actor Worker {
  state held: ReplyTo<int>? = null

  pub on crash_and_exit -> int {
    fail("boom")
  }

  pub on crash_record -> Boxed {
    fail("boom_record")
  }

  pub on queued_scalar -> int {
    123
  }

  pub on queued_record -> Boxed {
    Boxed { val: 456 }
  }

  pub on defer_then_exit -> int {
    let h = defer_reply()
    held = h
    self.send_after(5ms, do_stop)
    h
  }

  on do_stop {
    self.stop()
  }
}

actor Scenario {
  state done: ReplyTo<bool>? = null
  state failed_scalar = 0
  state dead_scalar_named = 0
  state dead_scalar_inline = 0
  state failed_record = 0
  state dead_record_named = 0
  state dead_record_inline = 0
  state deferred_exit_failed = 0
  state callbacks = 0

  pub on run -> bool {
    let h = defer_reply()
    done = h

    // 1. Worker crashes on first message; queued scalar & record asks must see Reply::Dead.
    let w1 = spawn Worker()
    let _ = w1.ask(crash_and_exit, timeout: 2s, then: on_crash_scalar)
    let _ = w1.ask(queued_scalar, timeout: 2s, then: on_queued_scalar_named)
    let _ = w1.ask(queued_scalar, timeout: 2s) then {
      Reply::Dead => { dead_scalar_inline += 1; self.tell(check_done) }
      _ => { self.tell(check_done) }
    }

    // 2. Same for record replies (crash -> Failed, queued -> Dead for named & inline).
    let w2 = spawn Worker()
    let _ = w2.ask(crash_record, timeout: 2s, then: on_crash_record)
    let _ = w2.ask(queued_record, timeout: 2s, then: on_queued_record_named)
    let _ = w2.ask(queued_record, timeout: 2s) then {
      Reply::Dead => { dead_record_inline += 1; self.tell(check_done) }
      _ => { self.tell(check_done) }
    }

    // 3. Deferred reply holder exits cleanly -> must stay Reply::Failed (not Dead).
    let w3 = spawn Worker()
    let _ = w3.ask(defer_then_exit, timeout: 2s, then: on_deferred_exit)

    h
  }

  on reply on_crash_scalar(_id: req, res: Reply<int>) {
    match res {
      Reply::Failed(_) => { failed_scalar += 1 }
      _ => {}
    }
    self.tell(check_done)
  }

  on reply on_queued_scalar_named(_id: req, res: Reply<int>) {
    match res {
      Reply::Dead => { dead_scalar_named += 1 }
      _ => {}
    }
    self.tell(check_done)
  }

  on reply on_crash_record(_id: req, res: Reply<Boxed>) {
    match res {
      Reply::Failed(_) => { failed_record += 1 }
      _ => {}
    }
    self.tell(check_done)
  }

  on reply on_queued_record_named(_id: req, res: Reply<Boxed>) {
    match res {
      Reply::Dead => { dead_record_named += 1 }
      _ => {}
    }
    self.tell(check_done)
  }

  on reply on_deferred_exit(_id: req, res: Reply<int>) {
    match res {
      Reply::Failed(_) => { deferred_exit_failed += 1 }
      _ => {}
    }
    self.tell(check_done)
  }

  on check_done {
    callbacks += 1
    if callbacks == 7 {
      let ok = failed_scalar == 1
      let ok2 = dead_scalar_named == 1 && dead_scalar_inline == 1
      let ok3 = failed_record == 1 && dead_record_named == 1 && dead_record_inline == 1
      let ok4 = deferred_exit_failed == 1
      if let h = done {
        done = null
        let _ = h.reply(ok && ok2 && ok3 && ok4)
      }
    }
  }
}

test "Reply::Dead vs Reply::Failed boundaries" {
  run_actor(Scenario)
}
"#;
    let manifest = json!({
        "name": "reply-dead-vs-failed",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Scenario"
    });
    let project = Project::new("boundaries", manifest, src);
    let output = project.run_wings(&["test", "main.wings"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "wings test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
}
