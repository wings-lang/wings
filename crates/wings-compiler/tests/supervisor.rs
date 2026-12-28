use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build_app, check, check_file};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-sup-{}-{}",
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

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn compiles_declarative_supervisors_and_nested_tree_to_bundle() {
    let dir = TempDir::new();
    let source = r#"
    actor Worker(seed: int, label: str) {
      state count = seed
      state tag = label

      on read -> int => count
      on bump(by: int) -> int {
        count += by
        count
      }
      on crash {
        fail("worker crash")
      }
    }

    supervisor LeafSup(base: int) {
      strategy: one_for_one
      max_restarts: 3
      within: 5s
      child primary: Worker(base, "p") restart: permanent
      child helper: Worker(base + 1, "h") restart: transient
      child oneshot: Worker(0, "t") restart: temporary
    }

    supervisor RootSup {
      strategy: one_for_all
      max_restarts: 2
      within: 10s
      child leaf: LeafSup(10)
      child sidecar: Worker(99, "s")
    }

    actor Main {
      state root: pid<RootSup>? = null
      state last_pid: pid<Worker>? = null
      state root_dead = false

      on boot -> pid<RootSup> {
        let sup = spawn RootSup()
        sup.monitor(on_root_down)
        root = sup
        let _ = sup.ask(sidecar(), timeout: 1s, then: got_sidecar)
        sup
      }

      on reply got_sidecar(_id: req, res: Reply<pid<Worker>?>) {
        if let Reply::Ok(w) = res {
          last_pid = w
        }
      }

      on down on_root_down(_dead: pid<RootSup>, _reason: ExitReason) {
        root_dead = true
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let out = dir.artifact();
    build_app(&analysis, &out).expect("build_app supervisor bundle");
    let bundle_json = fs::read_to_string(out.join("manifest.json")).expect("read manifest.json");
    assert!(bundle_json.contains("\"process\": \"LeafSup\""));
    assert!(bundle_json.contains("\"process\": \"RootSup\""));
    assert!(bundle_json.contains("\"strategy\": \"OneForOne\""));
    assert!(bundle_json.contains("\"strategy\": \"OneForAll\""));
    assert!(bundle_json.contains("\"restart\": \"Permanent\""));
    assert!(bundle_json.contains("\"restart\": \"Transient\""));
    assert!(bundle_json.contains("\"restart\": \"Temporary\""));
    assert!(bundle_json.contains("\"kind\": \"Supervisor\""));
}

#[test]
fn supervisor_modifier_remains_contextual_identifier() {
    let source = r#"
    actor Contextual {
      state supervisor = 0

      on supervisor(strategy: int) -> int {
        let permanent = strategy + 1
        supervisor = permanent
        supervisor
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "expected no diagnostics, got {:?}",
        analysis.diagnostics
    );
}

#[test]
fn rejects_invalid_supervisor_specs_cycles_and_depth() {
    let missing_fields = r#"
    actor W { on ping {} }
    supervisor Bad {
      strategy: one_for_one
      child w: W()
    }
    "#;
    assert!(!check(missing_fields).diagnostics.is_empty());

    let self_cycle = r#"
    supervisor Loop {
      strategy: one_for_one
      max_restarts: 1
      within: 1s
      child again: Loop()
    }
    "#;
    assert!(!check(self_cycle).diagnostics.is_empty());

    let mutual_cycle = r#"
    supervisor A {
      strategy: one_for_one
      max_restarts: 1
      within: 1s
      child b: B()
    }
    supervisor B {
      strategy: one_for_one
      max_restarts: 1
      within: 1s
      child a: A()
    }
    "#;
    assert!(!check(mutual_cycle).diagnostics.is_empty());

    let bad_restarts = r#"
    actor W { on ping {} }
    supervisor TooMany {
      strategy: one_for_one
      max_restarts: 65
      within: 1s
      child w: W()
    }
    "#;
    assert!(!check(bad_restarts).diagnostics.is_empty());

    let bad_args = r#"
    actor W(x: int) { state v = x; on read -> int => v }
    supervisor BadArgs {
      strategy: one_for_one
      max_restarts: 1
      within: 1s
      child w: W("nope")
    }
    "#;
    assert!(!check(bad_args).diagnostics.is_empty());
}

#[test]
fn supports_cross_file_pub_supervisor_import() {
    let dir = TempDir::new();
    let workers_path = dir.0.join("workers.wings");
    let main_path = dir.0.join("main.wings");
    fs::write(
        &workers_path,
        r#"
        pub actor Worker(seed: int) {
          state n = seed
          on read -> int => n
        }
        pub supervisor WorkerSup(seed: int) {
          strategy: one_for_one
          max_restarts: 2
          within: 5s
          child worker: Worker(seed)
        }
        "#,
    )
    .unwrap();
    fs::write(
        &main_path,
        r#"
        import "./workers.wings" { Worker, WorkerSup }
        actor Main {
          state sup: pid<WorkerSup>? = null
          on start -> pid<WorkerSup> {
            let s = spawn WorkerSup(42)
            sup = s
            s
          }
        }
        "#,
    )
    .unwrap();
    let mod_analysis = check_file(&main_path);
    assert!(
        mod_analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        mod_analysis.diagnostics
    );
    let out = dir.artifact();
    let analysis = mod_analysis.analysis.as_ref().expect("merged analysis");
    build_app(analysis, &out).expect("cross-file supervisor build");
    let bundle_json = fs::read_to_string(out.join("manifest.json")).unwrap();
    assert!(bundle_json.contains("\"process\": \"WorkerSup\""));
    assert!(bundle_json.contains("\"supervisor\":"));
}
