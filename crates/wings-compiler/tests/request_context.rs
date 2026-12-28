use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, build_app, check};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempArtifactDir(PathBuf);

impl TempArtifactDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-req-ctx-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }
}

impl Drop for TempArtifactDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn compiles_on_down_req_state_and_reply_context() {
    let directory = TempArtifactDir::new();
    let source = r#"
    actor Worker {
      pub on fetch(key: str) -> str => f"val:{key}"
    }

    actor Main {
      state worker: pid<Worker>? = null
      state inflight: req? = null
      state last_tag = ""
      state last_res = ""
      state down_count = 0

      on start {
        let w = spawn Worker()
        worker = w
        w.monitor(worker_down)
      }

      on load(key: str, tag: str, raw: bytes, attempt: int, flag: bool) {
        let w = worker else { return }
        if let prev = inflight {
          prev.cancel()
        }
        inflight = w.ask(fetch(key), timeout: 1s, then: on_fetch(tag, raw, attempt, flag, w))
      }

      on reply on_fetch(
        id: req,
        tag: str,
        raw: bytes,
        attempt: int,
        flag: bool,
        origin: pid<Worker>,
        res: Reply<str>,
      ) {
        if let cur = inflight {
          if cur != id {
            return
          }
        } else {
          return
        }
        inflight = null
        last_tag = tag
        if flag && attempt > 0 && raw.len() >= 0 && origin == worker {
          match res {
            Reply::Ok(v) => last_res = v
            _ => last_res = "err"
          }
        }
      }

      on down worker_down(dead: pid<Worker>, reason: ExitReason) {
        if worker == dead {
          worker = null
          down_count += 1
        }
      }

      on status -> str => f"{last_tag}:{last_res}:{down_count}"
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let output = directory.artifact();
    build_app(&analysis, &output).unwrap();
    let bundle_json = fs::read_to_string(output.join("manifest.json")).unwrap();
    assert!(
        bundle_json.contains("\"kind\": \"Reply\"") || bundle_json.contains("\"kind\":\"Reply\"")
    );
    assert!(
        bundle_json.contains("\"kind\": \"Down\"") || bundle_json.contains("\"kind\":\"Down\"")
    );
    assert!(bundle_json.contains("\"context\""));
}

#[test]
fn compiles_single_actor_req_optional_and_context_roundtrip() {
    let directory = TempArtifactDir::new();
    let source = r#"
    actor SelfClient {
      state pending: req? = null
      state sum = 0

      on compute(n: int) -> int => n * 2

      on kick(n: int, bias: int) {
        if let old = pending {
          old.cancel()
        }
        pending = self.ask(compute(n), timeout: 500ms, then: done(bias))
      }

      on reply done(id: req, bias: int, res: Reply<int>) {
        if let cur = pending {
          if cur != id {
            return
          }
        } else {
          return
        }
        pending = null
        match res {
          Reply::Ok(v) => sum = v + bias
          _ => ()
        }
      }

      on read -> int => sum
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let output = directory.artifact();
    build(&analysis, &output).unwrap();
    let manifest_json = fs::read_to_string(output.join("manifest.json")).unwrap();
    assert!(
        manifest_json.contains("\"kind\": \"Reply\"")
            || manifest_json.contains("\"kind\":\"Reply\"")
    );
    assert!(manifest_json.contains("\"context\""));
}

#[test]
fn compiles_dynamic_request_handle_collections() {
    let directory = TempArtifactDir::new();
    let source = r#"
    actor Handles {
      state pending: map<int, req> = #{}
      state issued: [req] = []
      state total = 0

      on work(value: int) -> int => value

      on start {
        let first = self.ask(work(1), timeout: 500ms, then: done(0))
        let second = self.ask(work(2), timeout: 500ms, then: done(1))
        pending = pending.set(0, first).set(1, second)
        issued = [second, ..[first]]
        for (_, handle) in pending { handle.cancel() }
        pending = #{}
        for handle in issued { handle.cancel() }
        issued = []
        if let found = pending.get(0) { found.cancel() }
        if let found = issued[0] { found.cancel() }
      }

      on reply done(id: req, slot: int, res: Reply<int>) {
        pending = pending.remove(slot)
        match res {
          Reply::Ok(value) => total += value
          _ => ()
        }
      }

      on read -> int => total
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let output = directory.artifact();
    build(&analysis, &output).unwrap();
    let manifest_json = fs::read_to_string(output.join("manifest.json")).unwrap();
    assert!(manifest_json.contains("\"RequestId\""), "{manifest_json}");
}

#[test]
fn rejects_system_handler_misuse_and_invalid_req_contexts() {
    for (source, expected) in [
        (
            "actor P { on down died(p: pid, r: ExitReason) {} on go { self.tell(died(self, ExitReason::Normal)) } }",
            "cannot be sent directly",
        ),
        (
            "actor P { on reply done(id: req, res: Reply<int>) {} on go { self.send_after(10ms, done) } }",
            "cannot be scheduled with send_after",
        ),
        (
            "actor P { on died(p: pid, r: ExitReason) {} on go { self.monitor(died) } }",
            "on down",
        ),
        ("struct Bad { r: req } actor P { on ping {} }", "req"),
        ("actor P { state r: req = null on ping {} }", "req?"),
        (
            "actor P { on read -> int => 1 on reply done(id: req, tag: str, res: Reply<int>) {} on go { let _ = self.ask(read, timeout: 10ms, then: done(123)) } }",
            "expected str",
        ),
    ] {
        let result = check(source);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|d| d.message.contains(expected)),
            "expected diagnostic containing {expected:?} for {source}, got {:?}",
            result.diagnostics
        );
    }
}
