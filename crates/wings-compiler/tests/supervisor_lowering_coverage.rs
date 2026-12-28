use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build_app, check};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-sup-cov-{}-{}",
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
fn lowers_supervisor_with_multiple_init_params_and_top_level_functions() {
    let source = r#"
    const RESTARTS = 2

    fn bump_seed(x: int) -> int => x + 1

    actor Worker(seed: int, label: str) {
      state count = seed
      state tag = label
      on read -> int => count
    }

    supervisor Sup(base: int, label: str) {
      strategy: one_for_one
      max_restarts: RESTARTS
      within: 5s
      child worker: Worker(bump_seed(base), label) restart: transient
    }

    actor Main {
      state sup: pid<Sup>? = null
      on boot -> pid<Sup> {
        let s = spawn Sup(10, "x")
        sup = s
        s
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let dir = TempDir::new();
    let out = dir.artifact();
    build_app(&analysis, &out).expect("build_app supervisor bundle");
    let bundle_json = fs::read_to_string(out.join("manifest.json")).expect("read manifest.json");
    assert!(bundle_json.contains("\"process\": \"Sup\""));
    assert!(bundle_json.contains("\"supervisor\":"));
}
