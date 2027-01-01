use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;
use wings_compiler::{check, explain_build, lower_app, requirements};
use wings_ir::{Operation, PidTarget};

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Project(PathBuf);

impl Project {
    fn new(name: &str, manifest: serde_json::Value, source: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-service-test-{name}-{}-{}",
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

fn app_manifest() -> serde_json::Value {
    json!({
        "name": "svc-app",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Main"
    })
}

#[test]
fn single_candidate_service_call_lowers_to_direct_dispatch_without_branch() {
    let src = r#"
pub service UserStore {
  pub on put(key: str, value: str) -> bool
  pub on get(key: str) -> str
}

actor MemoryStore impl UserStore {
  state data: map<str, str> = #{}
  pub on put(key: str, value: str) -> bool { data[key] = value; true }
  pub on get(key: str) -> str { data.get(key) ?? "missing" }
}

actor UserService(store: pid<UserStore>) {
  state store_pid = store
  pub on save(k: str, v: str) {
    let _ = store_pid.ask(put(k, v), timeout: 50ms, then: done)
  }
  on reply done(_id: req, _res: Reply<bool>) {}
}

actor Main {
  pub on start {
    let st = spawn MemoryStore()
    let svc = spawn UserService(st)
    svc.tell(save("k", "v"))
  }
}
"#;
    let analysis = check(src);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let programs = lower_app(&analysis).expect("lower_app failed");
    let svc = programs
        .iter()
        .find(|p| p.name == "UserService")
        .expect("missing UserService");
    let save = svc
        .handlers
        .iter()
        .find(|h| h.name == "save")
        .expect("missing save handler");
    let if_count = save
        .function
        .instructions
        .iter()
        .filter(|i| matches!(i.operation, Operation::If(_)))
        .count();
    let req_count = save
        .function
        .instructions
        .iter()
        .filter(|i| {
            matches!(
                i.operation,
                Operation::Request {
                    target: PidTarget::External { .. },
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        if_count, 0,
        "single-candidate dispatch must not emit branches"
    );
    assert_eq!(req_count, 1, "expected single direct external Request");
}

#[test]
fn multi_candidate_service_call_lowers_to_bounded_static_branch() {
    let src = r#"
pub service UserStore {
  pub on put(key: str, value: str) -> bool
  pub on get(key: str) -> str
}

actor StoreA impl UserStore {
  state data: map<str, str> = #{}
  pub on put(key: str, value: str) -> bool { data[key] = value; true }
  pub on get(key: str) -> str { data.get(key) ?? "missing" }
}

actor StoreB impl UserStore {
  state data: map<str, str> = #{}
  pub on extra_op {}
  pub on get(key: str) -> str { data.get(key) ?? "missing" }
  pub on put(key: str, value: str) -> bool { data[key] = value; true }
}

actor UserService(store: pid<UserStore>) {
  state store_pid = store
  pub on save(k: str, v: str) {
    let _ = store_pid.ask(put(k, v), timeout: 50ms, then: done)
  }
  on reply done(_id: req, _res: Reply<bool>) {}
}

actor Gateway(store: pid<UserStore>) {
  state inner = store
  pub on start {
    let svc = spawn UserService(inner)
    svc.tell(save("k", "v"))
  }
}

actor Main {
  pub on start {
    let g1 = spawn Gateway(spawn StoreA())
    let g2 = spawn Gateway(spawn StoreB())
    g1.tell(start)
    g2.tell(start)
  }
}
"#;
    let analysis = check(src);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let programs = lower_app(&analysis).expect("lower_app failed");
    let svc = programs
        .iter()
        .find(|p| p.name == "UserService")
        .expect("missing UserService");
    let save = svc
        .handlers
        .iter()
        .find(|h| h.name == "save")
        .expect("missing save handler");
    let if_count = save
        .function
        .instructions
        .iter()
        .filter(|i| matches!(i.operation, Operation::If(_)))
        .count();
    let req_ops: Vec<(usize, usize)> = save
        .function
        .instructions
        .iter()
        .filter_map(|i| match i.operation {
            Operation::Request {
                target: PidTarget::External { actor, .. },
                handler,
                ..
            } => Some((actor, handler)),
            _ => None,
        })
        .collect();
    assert_eq!(if_count, 1, "two candidates should emit one tag branch");
    assert_eq!(
        req_ops.len(),
        2,
        "expected one external Request per candidate"
    );
    // StoreA.put is handler 0, StoreB.put is handler 2 (different declaration orders).
    assert_ne!(
        req_ops[0].1, req_ops[1].1,
        "each candidate must resolve its own handler index"
    );
}

#[test]
fn capability_boundaries_for_memory_only_both_and_exported_backend() {
    let base_defs = r#"
pub service UserStore {
  pub on get(key: str) -> str
}

actor MemoryStore impl UserStore {
  pub on get(key: str) -> str { "mem" }
}

actor UserService(store: pid<UserStore>) {
  state store_pid = store
  pub on load(k: str) {
    let _ = store_pid.ask(get(k), timeout: 50ms, then: done)
  }
  on reply done(_id: req, _res: Reply<str>) {}
}
"#;

    let real_store_private = r#"
actor RealStore impl UserStore {
  state pending: ReplyTo<str>? = null
  pub on get(key: str) -> str {
    let h = defer_reply()
    pending = h
    let _ = hostcall_async("io.store", b"", 50ms, then: done)
    h
  }
  on reply done(_id: req, _res: Reply<bytes>) {
    if let h = pending { pending = null; let _ = h.reply("real") }
  }
}
"#;

    let real_store_pub = real_store_private.replace("actor RealStore", "pub actor RealStore");

    // Case 1: Only MemoryStore injected -> RealStore trimmed, no io.store capability or driver.
    let mem_only_src = format!(
        "{base_defs}{real_store_private}\nactor Main {{\n  pub on start {{\n    let svc = spawn UserService(spawn MemoryStore())\n    svc.tell(load(\"k\"))\n  }}\n}}\n"
    );
    let p1 = Project::new("mem-only", app_manifest(), &mem_only_src);
    let a1 = wings_compiler::check_file(&p1.0.join("main.wings"))
        .analysis
        .unwrap();
    let reqs1: Vec<_> = requirements(&a1).collect();
    assert!(
        reqs1.is_empty(),
        "memory-only build must have no host capabilities: {reqs1:?}"
    );
    let plan1 = explain_build(&a1, "build-exe", None).unwrap();
    assert!(plan1.contains("trimmed:\n  actor RealStore"), "{plan1}");
    assert!(plan1.contains("linked drivers: none"), "{plan1}");

    // Case 2: Both injected -> both retained, io.store included.
    let both_src = format!(
        "{base_defs}{real_store_private}\nactor Main {{\n  pub on start {{\n    let s1 = spawn UserService(spawn MemoryStore())\n    let s2 = spawn UserService(spawn RealStore())\n    s1.tell(load(\"k\"))\n    s2.tell(load(\"k\"))\n  }}\n}}\n"
    );
    let p2 = Project::new("both", app_manifest(), &both_src);
    let a2 = wings_compiler::check_file(&p2.0.join("main.wings"))
        .analysis
        .unwrap();
    let reqs2: Vec<_> = requirements(&a2).collect();
    assert!(
        reqs2
            .iter()
            .any(|(a, c, _)| *a == "RealStore" && *c == "io.store"),
        "{reqs2:?}"
    );
    let plan2 = explain_build(&a2, "build-exe", None).unwrap();
    assert!(
        plan2.contains("actor RealStore\n    reason: entry Main -> RealStore"),
        "{plan2}"
    );
    assert!(plan2.contains("linked drivers: store"), "{plan2}");

    // Case 3: RealStore not injected, but retained via export root -> still retained with io.store.
    let exported_src = format!(
        "{base_defs}{real_store_pub}\nactor Main {{\n  pub on start {{\n    let svc = spawn UserService(spawn MemoryStore())\n    svc.tell(load(\"k\"))\n  }}\n}}\n"
    );
    let p3 = Project::new("exported", app_manifest(), &exported_src);
    let a3 = wings_compiler::check_file(&p3.0.join("main.wings"))
        .analysis
        .unwrap();
    let reqs3: Vec<_> = requirements(&a3).collect();
    assert!(
        reqs3
            .iter()
            .any(|(a, c, _)| *a == "RealStore" && *c == "io.store"),
        "{reqs3:?}"
    );
    let plan3 = explain_build(&a3, "build-exe", None).unwrap();
    assert!(
        plan3.contains("actor RealStore\n    reason: export RealStore"),
        "{plan3}"
    );
    assert!(plan3.contains("linked drivers: store"), "{plan3}");
}

#[test]
fn multi_impl_end_to_end_runtime_test_with_forwarding_and_different_handler_orders() {
    let src = r#"
pub service UserStore {
  pub on put(key: str, value: str) -> bool
  pub on get(key: str) -> str
}

actor PrimaryStore impl UserStore {
  state data: map<str, str> = #{}
  state puts = 0
  state gets = 0

  pub on put(key: str, value: str) -> bool {
    puts += 1
    data[key] = "primary:" + value
    true
  }

  pub on get(key: str) -> str {
    gets += 1
    data.get(key) ?? "missing"
  }

  pub on stats -> int => puts * 100 + gets
}

actor SecondaryStore impl UserStore {
  state data: map<str, str> = #{}
  state puts = 0
  state gets = 0

  pub on noop {}

  pub on get(key: str) -> str {
    gets += 1
    data.get(key) ?? "missing"
  }

  pub on stats -> int => puts * 100 + gets

  pub on put(key: str, value: str) -> bool {
    puts += 1
    data[key] = "secondary:" + value
    true
  }
}

actor UserService(store: pid<UserStore>) {
  state store_pid = store
  state pending_put: ReplyTo<bool>? = null
  state pending_get: ReplyTo<str>? = null

  pub on save(k: str, v: str) -> bool {
    let h = defer_reply()
    pending_put = h
    let _ = store_pid.ask(put(k, v), timeout: 100ms, then: on_put)
    h
  }

  on reply on_put(_id: req, res: Reply<bool>) {
    let h = pending_put else { return }
    pending_put = null
    let ok = match res { Reply::Ok(v) => v, _ => false }
    let _ = h.reply(ok)
  }

  pub on load(k: str) -> str {
    let h = defer_reply()
    pending_get = h
    let _ = store_pid.ask(get(k), timeout: 100ms, then: on_get)
    h
  }

  on reply on_get(_id: req, res: Reply<str>) {
    let h = pending_get else { return }
    pending_get = null
    let out = match res { Reply::Ok(v) => v, _ => "err" }
    let _ = h.reply(out)
  }
}

// Forwards pid<UserStore> through a constructor layer.
actor Gateway(store: pid<UserStore>) {
  state inner_store = store
  state svc: pid<UserService>? = null

  pub on init -> pid<UserService> {
    let s = spawn UserService(inner_store)
    svc = s
    s
  }
}

actor MultiImplScenario {
  state done: ReplyTo<bool>? = null
  state p_store: pid<PrimaryStore>? = null
  state s_store: pid<SecondaryStore>? = null
  state svc1: pid<UserService>? = null
  state svc2: pid<UserService>? = null
  state v1 = ""
  state v2 = ""

  pub on run -> bool {
    let h = defer_reply()
    done = h
    let ps = spawn PrimaryStore()
    let ss = spawn SecondaryStore()
    p_store = ps
    s_store = ss
    let g1 = spawn Gateway(ps)
    let g2 = spawn Gateway(ss)
    let _ = g1.ask(init, timeout: 100ms, then: got_svc1)
    let _ = g2.ask(init, timeout: 100ms, then: got_svc2)
    h
  }

  on reply got_svc1(_id: req, res: Reply<pid<UserService>>) {
    if let Reply::Ok(s) = res {
      svc1 = s
      let _ = s.ask(save("k", "alpha"), timeout: 100ms, then: saved1)
    }
  }

  on reply got_svc2(_id: req, res: Reply<pid<UserService>>) {
    if let Reply::Ok(s) = res {
      svc2 = s
      let _ = s.ask(save("k", "beta"), timeout: 100ms, then: saved2)
    }
  }

  on reply saved1(_id: req, res: Reply<bool>) {
    if let Reply::Ok(true) = res {
      if let s = svc1 {
        let _ = s.ask(load("k"), timeout: 100ms, then: loaded1)
      }
    }
  }

  on reply saved2(_id: req, res: Reply<bool>) {
    if let Reply::Ok(true) = res {
      if let s = svc2 {
        let _ = s.ask(load("k"), timeout: 100ms, then: loaded2)
      }
    }
  }

  on reply loaded1(_id: req, res: Reply<str>) {
    if let Reply::Ok(v) = res {
      v1 = v
      if v1 != "" && v2 != "" {
        self.tell(check_stats)
      }
    }
  }

  on reply loaded2(_id: req, res: Reply<str>) {
    if let Reply::Ok(v) = res {
      v2 = v
      if v1 != "" && v2 != "" {
        self.tell(check_stats)
      }
    }
  }

  on check_stats {
    if let ps = p_store {
      let _ = ps.ask(stats, timeout: 100ms, then: got_p_stats)
    }
  }

  on reply got_p_stats(_id: req, res: Reply<int>) {
    let p_ok = match res { Reply::Ok(101) => true, _ => false }
    if !p_ok {
      if let h = done { done = null; let _ = h.reply(false) }
      return
    }
    if let ss = s_store {
      let _ = ss.ask(stats, timeout: 100ms, then: got_s_stats)
    }
  }

  on reply got_s_stats(_id: req, res: Reply<int>) {
    let s_ok = match res { Reply::Ok(101) => true, _ => false }
    let ok = s_ok && v1 == "primary:alpha" && v2 == "secondary:beta"
    if let h = done { done = null; let _ = h.reply(ok) }
  }
}

test "multi-impl service dispatch isolates writes reads and call counts" {
  run_actor(MultiImplScenario)
}
"#;
    let manifest = json!({
        "name": "svc-e2e",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "MultiImplScenario"
    });
    let project = Project::new("multi-impl-e2e", manifest, src);
    let output = project.run_wings(&["test", "main.wings"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "wings test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
}

#[test]
fn rejects_build_when_service_call_has_no_reachable_candidates() {
    let src = r#"
pub service UserStore {
  pub on get(key: str) -> str
}

actor UnusedStore impl UserStore {
  pub on get(key: str) -> str { "unused" }
}

pub actor UserService(store: pid<UserStore>) {
  state s = store
  pub on load(k: str) {
    let _ = s.ask(get(k), timeout: 50ms, then: done)
  }
  on reply done(_id: req, _res: Reply<str>) {}
}

actor Main {
  pub on start {}
}
"#;
    let p = Project::new("no-cand", app_manifest(), src);
    let analysis = wings_compiler::check_file(&p.0.join("main.wings"))
        .analysis
        .expect("analysis should succeed");
    let err = lower_app(&analysis).expect_err("expected lowering error for unresolved candidates");
    assert!(
        err.contains("cannot determine candidate implementations for service 'UserStore'"),
        "unexpected error: {err}"
    );
}

#[test]
fn optional_struct_and_map_service_pids_dispatch_dynamically() {
    let src = r#"
pub service UserStore {
  pub on put(key: str, value: str) -> bool
  pub on get(key: str) -> str
}

struct StorePool {
  primary: pid<UserStore>,
  backup: pid<UserStore>?,
}

actor FastStore impl UserStore {
  state data: map<str, str> = #{}
  pub on put(key: str, value: str) -> bool {
    data[key] = "fast:" + value
    true
  }
  pub on get(key: str) -> str => data.get(key) ?? "missing"
}

actor SlowStore impl UserStore {
  state data: map<str, str> = #{}
  pub on noop {}
  pub on get(key: str) -> str => data.get(key) ?? "missing"
  pub on put(key: str, value: str) -> bool {
    data[key] = "slow:" + value
    true
  }
}

actor OptionalConsumer(maybe_store: pid<UserStore>?) {
  state store: pid<UserStore>? = maybe_store
  state pending: ReplyTo<str>? = null

  pub on is_set -> bool => store != null

  pub on fetch(key: str) -> str {
    let target = store else { return "none" }
    let h = defer_reply()
    pending = h
    let _ = target.ask(get(key), timeout: 100ms, then: on_get)
    h
  }

  on reply on_get(_id: req, res: Reply<str>) {
    let h = pending else { return }
    pending = null
    let out = match res { Reply::Ok(v) => v, _ => "err" }
    let _ = h.reply(out)
  }
}

actor PoolScenario {
  state done: ReplyTo<bool>? = null
  state pool: StorePool? = null
  state by_name: map<str, pid<UserStore>> = #{}
  state c_empty: pid<OptionalConsumer>? = null
  state c_filled: pid<OptionalConsumer>? = null
  state results: map<str, str> = #{}
  state empty_is_set = true
  state filled_is_set = false

  pub on run -> bool {
    let h = defer_reply()
    done = h
    let fast = spawn FastStore()
    let slow = spawn SlowStore()
    pool = StorePool { primary: fast, backup: slow }
    by_name["fast"] = fast
    by_name["slow"] = slow
    c_empty = spawn OptionalConsumer(null)
    c_filled = spawn OptionalConsumer(slow)

    if let p = pool {
      let _ = p.primary.ask(put("k", "p"), timeout: 100ms, then: saved_primary)
      let backup = p.backup ?? p.primary
      let _ = backup.ask(put("k", "b"), timeout: 100ms, then: saved_backup)
    }
    h
  }

  on reply saved_primary(_id: req, res: Reply<bool>) {
    if let Reply::Ok(true) = res {
      if let s = by_name.get("fast") {
        let _ = s.ask(get("k"), timeout: 100ms, then: got_fast)
      }
    }
  }

  on reply saved_backup(_id: req, res: Reply<bool>) {
    if let Reply::Ok(true) = res {
      if let s = by_name.get("slow") {
        let _ = s.ask(get("k"), timeout: 100ms, then: got_slow)
      }
      if let c = c_empty {
        let _ = c.ask(is_set, timeout: 100ms, then: got_empty_flag)
        let _ = c.ask(fetch("k"), timeout: 100ms, then: got_empty_val)
      }
      if let c = c_filled {
        let _ = c.ask(is_set, timeout: 100ms, then: got_filled_flag)
        let _ = c.ask(fetch("k"), timeout: 100ms, then: got_filled_val)
      }
    }
  }

  on reply got_fast(_id: req, res: Reply<str>) {
    if let Reply::Ok(v) = res { results["fast"] = v; self.tell(check_done) }
  }
  on reply got_slow(_id: req, res: Reply<str>) {
    if let Reply::Ok(v) = res { results["slow"] = v; self.tell(check_done) }
  }
  on reply got_empty_flag(_id: req, res: Reply<bool>) {
    if let Reply::Ok(v) = res { empty_is_set = v; self.tell(check_done) }
  }
  on reply got_filled_flag(_id: req, res: Reply<bool>) {
    if let Reply::Ok(v) = res { filled_is_set = v; self.tell(check_done) }
  }
  on reply got_empty_val(_id: req, res: Reply<str>) {
    if let Reply::Ok(v) = res { results["empty"] = v; self.tell(check_done) }
  }
  on reply got_filled_val(_id: req, res: Reply<str>) {
    if let Reply::Ok(v) = res { results["filled"] = v; self.tell(check_done) }
  }

  on check_done {
    if results.len() == 4 && !empty_is_set && filled_is_set {
      let ok1 = (results.get("fast") ?? "") == "fast:p"
      let ok2 = (results.get("slow") ?? "") == "slow:b"
      let ok3 = (results.get("empty") ?? "") == "none"
      let ok4 = (results.get("filled") ?? "") == "slow:b"
      if let h = done { done = null; let _ = h.reply(ok1 && ok2 && ok3 && ok4) }
    }
  }
}

test "optional struct and map pid<Service> values dispatch dynamically" {
  run_actor(PoolScenario)
}
"#;
    let manifest = json!({
        "name": "svc-ergonomics-e2e",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "PoolScenario"
    });
    let project = Project::new("svc-ergonomics-e2e", manifest, src);
    let output = project.run_wings(&["test", "main.wings"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "wings test failed:\nstdout: {stdout}\nstderr: {stderr}"
    );
}
