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
            "wings-deferred-record-{name}-{}-{}",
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
fn deferred_named_record_reply_matches_immediate_reply_across_record_shapes() {
    let src = r#"
struct ScalarRec {
  a: int,
  b: bool,
}

struct Inner {
  code: int,
  label: str,
}

struct RichRec {
  inner: Inner,
  nums: [int],
  tags: [str],
}

actor Responder {
  state pending_scalar: ReplyTo<ScalarRec>? = null
  state pending_rich: ReplyTo<RichRec>? = null
  state first_scalar_ok = false
  state replay_scalar_ok = true
  state first_rich_ok = false
  state replay_rich_ok = true

  pub on immediate_scalar(x: int) -> ScalarRec {
    ScalarRec { a: x * 2, b: x > 0 }
  }

  pub on deferred_scalar(x: int) -> ScalarRec {
    let h = defer_reply()
    pending_scalar = h
    self.tell(finish_scalar(x))
    h
  }

  on finish_scalar(x: int) {
    let h = pending_scalar else { return }
    pending_scalar = null
    let rec = ScalarRec { a: x * 2, b: x > 0 }
    first_scalar_ok = h.reply(rec)
    replay_scalar_ok = h.reply(rec)
  }

  pub on immediate_rich(x: int) -> RichRec {
    RichRec {
      inner: Inner { code: x + 1, label: "ok" },
      nums: [x, x + 1, x + 2],
      tags: ["alpha", "beta"],
    }
  }

  pub on deferred_rich(x: int) -> RichRec {
    let h = defer_reply()
    pending_rich = h
    self.tell(finish_rich(x))
    h
  }

  on finish_rich(x: int) {
    let h = pending_rich else { return }
    pending_rich = null
    let rec = RichRec {
      inner: Inner { code: x + 1, label: "ok" },
      nums: [x, x + 1, x + 2],
      tags: ["alpha", "beta"],
    }
    first_rich_ok = h.reply(rec)
    replay_rich_ok = h.reply(rec)
  }

  pub on flags -> bool {
    first_scalar_ok && !replay_scalar_ok && first_rich_ok && !replay_rich_ok
  }
}

actor Scenario {
  state resp: pid<Responder>? = null
  state done: ReplyTo<bool>? = null
  state imm_s: ScalarRec? = null
  state def_s: ScalarRec? = null
  state imm_r: RichRec? = null
  state def_r: RichRec? = null
  state step = 0

  pub on run -> bool {
    let r = spawn Responder()
    resp = r
    let h = defer_reply()
    done = h
    let _ = r.ask(immediate_scalar(21), timeout: 1s, then: got_imm_scalar)
    h
  }

  on reply got_imm_scalar(_id: req, res: Reply<ScalarRec>) {
    match res {
      Reply::Ok(v) => {
        imm_s = v
        if let r = resp {
          let _ = r.ask(deferred_scalar(21), timeout: 1s, then: got_def_scalar)
        }
      }
      _ => self.tell(abort),
    }
  }

  on reply got_def_scalar(_id: req, res: Reply<ScalarRec>) {
    match res {
      Reply::Ok(v) => {
        def_s = v
        if let r = resp {
          let _ = r.ask(immediate_rich(7), timeout: 1s, then: got_imm_rich)
        }
      }
      _ => self.tell(abort),
    }
  }

  on reply got_imm_rich(_id: req, res: Reply<RichRec>) {
    match res {
      Reply::Ok(v) => {
        imm_r = v
        if let r = resp {
          let _ = r.ask(deferred_rich(7), timeout: 1s, then: got_def_rich)
        }
      }
      _ => self.tell(abort),
    }
  }

  on reply got_def_rich(_id: req, res: Reply<RichRec>) {
    match res {
      Reply::Ok(v) => {
        def_r = v
        if let r = resp {
          let _ = r.ask(flags, timeout: 1s, then: got_flags)
        }
      }
      _ => self.tell(abort),
    }
  }

  on reply got_flags(_id: req, res: Reply<bool>) {
    let flags_ok = match res {
      Reply::Ok(v) => v,
      _ => false,
    }
    let is_rec = imm_s else { self.tell(abort); return }
    let ds_rec = def_s else { self.tell(abort); return }
    let ir_rec = imm_r else { self.tell(abort); return }
    let dr_rec = def_r else { self.tell(abort); return }
    let scalar_eq = is_rec.a == ds_rec.a && is_rec.b == ds_rec.b && ds_rec.a == 42 && ds_rec.b
    let inner_eq = ir_rec.inner.code == dr_rec.inner.code && ir_rec.inner.label == dr_rec.inner.label
    let inner_val = dr_rec.inner.code == 8 && dr_rec.inner.label == "ok"
    let nums_eq = ir_rec.nums.len() == dr_rec.nums.len() && dr_rec.nums.len() == 3 && (dr_rec.nums[0] ?? -1) == 7 && (dr_rec.nums[2] ?? -1) == 9
    let tags_eq = ir_rec.tags.len() == dr_rec.tags.len() && dr_rec.tags.len() == 2 && (dr_rec.tags[0] ?? "") == "alpha" && (dr_rec.tags[1] ?? "") == "beta"
    let rich_eq = inner_eq && inner_val && nums_eq && tags_eq
    if let h = done {
      done = null
      let _ = h.reply(flags_ok && scalar_eq && rich_eq)
    }
  }

  on abort {
    if let h = done {
      done = null
      let _ = h.reply(false)
    }
  }
}

test "deferred named record replies match immediate replies" {
  run_actor(Scenario)
}
"#;
    let manifest = json!({
        "name": "deferred-record-e2e",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Scenario"
    });
    let project = Project::new("shapes", manifest, src);
    let output = project.run_wings(&["test", "main.wings"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "wings test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
}
