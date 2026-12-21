use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, check};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-compiler-hostcall-test-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn artifact(&self) -> PathBuf {
        self.0.join("artifact")
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn hostcall_builtin_compiles_to_aot_artifact() {
    let directory = Directory::new();
    let source = r#"
    actor ClockClient {
      on now() -> bytes {
        hostcall("clock.now_ms", b"", 1000)
      }
    }
    "#;
    build(&check(source), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}

#[test]
fn hostcall_async_builtin_compiles_to_aot_artifact() {
    let directory = Directory::new();
    let source = r#"
    actor IoClient {
      state pending: req? = null
      on fire {
        pending = hostcall_async("io.echo", b"ping", 1000, then: io_done)
      }
      on reply io_done(id: req, res: Reply<bytes>) {}
    }
    "#;
    build(&check(source), &directory.artifact()).unwrap();
    assert!(directory.artifact().join("manifest.json").is_file());
}
