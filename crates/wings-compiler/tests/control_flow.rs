use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, check};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempArtifactDir(PathBuf);

impl TempArtifactDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-control-flow-{}-{}",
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
fn compiles_return_break_continue_and_let_else() {
    let directory = TempArtifactDir::new();
    let source = r#"
    actor ControlFlow {
      state count = 0
      state maybe: int? = null
      state label = "init"

      fn search(xs: [int], target: int) -> int {
        var found = -1
        for x in xs {
          if x < 0 { continue }
          if x == target {
            found = x
            break
          }
        }
        if found >= 0 { return found }
        0
      }

      fn nested_sum(n: int) -> int {
        var total = 0
        for i in 0..=n {
          if i == 2 { continue }
          for j in 0..n {
            if j == 1 { continue }
            if j >= 3 { break }
            total += i + j
          }
          if i >= 4 { break }
        }
        total
      }

      fn labeled_scan(n: int) -> int {
        var total = 0
        'outer: for i in 0..n {
          for j in 0..n {
            if j == 2 { continue 'outer }
            if i == 3 && j == 1 { break 'outer }
            total += 1
          }
          total += 10
        }
        total
      }

      on early_commit(v: int) -> bool {
        count += v
        label = "updated"
        if count > 10 { return false }
        true
      }

      on labeled(n: int) -> int => labeled_scan(n)

      on guard_opt(xs: [int]) -> int {
        let base = maybe else { return -1 }
        let [first, ..rest] = xs else { return base }
        count += base + first + search(rest, first) + nested_sum(4)
        count
      }

      on set_maybe(v: int) {
        maybe = v
        if v < 0 { return }
        label = "positive"
      }
    }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "diagnostics: {:?}",
        analysis.diagnostics
    );
    let artifact = directory.artifact();
    build(&analysis, &artifact).unwrap();
    assert!(artifact.join("manifest.json").is_file());
}
