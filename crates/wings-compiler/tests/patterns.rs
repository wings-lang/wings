use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, check};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempArtifactDir(PathBuf);

impl TempArtifactDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-patterns-{}-{}",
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
fn compiles_unified_patterns_general_if_let_or_patterns_and_guards() {
    let directory = TempArtifactDir::new();
    let source = r#"
    enum Token { Num(int), Alt(int), Empty }
    actor PatternDemo {
      on eval(xs: [int], tok: Token, threshold: int) -> int {
        let head_sum = match xs {
          [a, b, .._] if a + b > threshold => a + b,
          [0, .._] | [] => 0,
          [a, .._] => a,
        }
        let tok_val = if let Token::Num(n) | Token::Alt(n) = tok { n } else { -1 }
        let list_val = if let [first, .._] = xs { first } else { 0 }
        head_sum + tok_val + list_val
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
