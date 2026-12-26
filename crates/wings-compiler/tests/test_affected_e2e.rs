use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;

fn wings_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_wings"))
}

fn run_wings_test(
    proj: &Path,
    cache_dir: &Path,
    affected: bool,
    affected_files: Option<&str>,
    extra_args: &[&str],
) -> std::process::Output {
    let mut cmd = Command::new(wings_bin());
    cmd.arg("test").arg(proj);
    if affected {
        cmd.arg("--affected");
    }
    cmd.args(extra_args);
    cmd.env("WINGS_CACHE_DIR", cache_dir);
    if let Some(files) = affected_files {
        cmd.env("WINGS_AFFECTED_FILES", files);
    } else {
        cmd.env_remove("WINGS_AFFECTED_FILES");
    }
    cmd.output().unwrap()
}

fn setup_multi_module_project(root: &Path) {
    let src = root.join("src");
    fs::create_dir_all(&src).unwrap();
    let manifest = json!({
        "name": "affected_proj",
        "kind": "lib",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "src/lib.wings"
    });
    fs::write(
        root.join("wings.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();
    fs::write(
        src.join("lib.wings"),
        "pub import \"./reexport\" { helper, Worker }\n",
    )
    .unwrap();
    fs::write(
        src.join("leaf.wings"),
        "pub fn helper(x: int) -> int => x + 1\npub actor Worker {\n  pub on ping(v: int) -> int => v + 10\n}\n",
    )
    .unwrap();
    fs::write(
        src.join("reexport.wings"),
        "pub import \"./leaf\" { helper, Worker }\n",
    )
    .unwrap();
    fs::write(
        src.join("caller_test.wings"),
        r#"import "./reexport" { helper, Worker }

actor Caller {
  state w: pid<Worker>? = null
  state done: ReplyTo<bool>? = null

  pub on run -> bool {
    let h = defer_reply()
    done = h
    let target = spawn Worker()
    w = target
    let _ = target.ask(ping(5), timeout: 100ms, then: got)
    h
  }

  on reply got(_id: req, res: Reply<int>) {
    let ok = match res { Reply::Ok(v) => v == 15, _ => false }
    if let d = done {
      done = null
      let _ = d.reply(ok)
    }
  }
}

test "leaf helper works" {
  assert_eq(helper(4), 5)
}

test "cross file message works" {
  run_actor(Caller)
}
"#,
    )
    .unwrap();
    fs::write(
        src.join("unrelated_test.wings"),
        "test \"unrelated passes\" { assert_eq(1 + 1, 2) }\n",
    )
    .unwrap();
}

#[test]
fn affected_matches_cold_full_across_edits_reexports_messages_doubles_and_fallbacks() {
    let temp = tempfile::tempdir().unwrap();
    let proj = temp.path().join("proj");
    let warm_cache = temp.path().join("warm-cache");
    setup_multi_module_project(&proj);

    // Baseline cold full run passes.
    let cold_base = run_wings_test(&proj, &temp.path().join("cold-0"), false, None, &[]);
    assert!(
        cold_base.status.success(),
        "baseline full run failed: {}",
        String::from_utf8_lossy(&cold_base.stderr)
    );

    // 1. Leaf function breakage: affected must catch failure and omit unrelated.
    let leaf_path = proj.join("src/leaf.wings");
    let orig_leaf = fs::read_to_string(&leaf_path).unwrap();
    fs::write(&leaf_path, orig_leaf.replace("x + 1", "x + 99")).unwrap();
    let aff_leaf = run_wings_test(
        &proj,
        &warm_cache,
        true,
        Some(leaf_path.to_str().unwrap()),
        &[],
    );
    let cold_leaf = run_wings_test(&proj, &temp.path().join("cold-1"), false, None, &[]);
    assert!(!aff_leaf.status.success(), "affected missed leaf failure");
    assert!(!cold_leaf.status.success());
    assert!(
        String::from_utf8_lossy(&aff_leaf.stdout).contains("omitted 1 unchanged file(s)"),
        "expected unrelated_test.wings to be omitted: {}",
        String::from_utf8_lossy(&aff_leaf.stdout)
    );

    // Re-running after failure must NOT reuse cached success.
    let aff_leaf_retry = run_wings_test(
        &proj,
        &warm_cache,
        true,
        Some(leaf_path.to_str().unwrap()),
        &[],
    );
    assert!(
        !aff_leaf_retry.status.success(),
        "retry after failure must still fail"
    );

    // 2. Public signature change on cross-file actor message handler.
    fs::write(&leaf_path, orig_leaf.replace("v + 10", "v + 20")).unwrap();
    let aff_msg = run_wings_test(
        &proj,
        &warm_cache,
        true,
        Some(leaf_path.to_str().unwrap()),
        &[],
    );
    let cold_msg = run_wings_test(&proj, &temp.path().join("cold-2"), false, None, &[]);
    assert!(
        !aff_msg.status.success(),
        "affected missed cross-file actor message failure"
    );
    assert!(!cold_msg.status.success());

    // Restore leaf.
    fs::write(&leaf_path, &orig_leaf).unwrap();

    // 3. Re-export file edit triggers caller_test.
    let reexport_path = proj.join("src/reexport.wings");
    let aff_reexport = run_wings_test(
        &proj,
        &warm_cache,
        true,
        Some(reexport_path.to_str().unwrap()),
        &[],
    );
    assert!(aff_reexport.status.success());
    assert!(
        String::from_utf8_lossy(&aff_reexport.stdout).contains("caller_test.wings"),
        "expected reexport change to select caller_test.wings"
    );

    // 4. Host double override (--reject-host) conservatively runs all tests.
    let aff_double = run_wings_test(
        &proj,
        &warm_cache,
        true,
        Some(leaf_path.to_str().unwrap()),
        &["--reject-host", "io.tcp"],
    );
    assert!(aff_double.status.success());
    assert!(
        String::from_utf8_lossy(&aff_double.stdout).contains("host double/rejection override"),
        "expected conservative full run on host override: {}",
        String::from_utf8_lossy(&aff_double.stdout)
    );

    // 5. Deletion / rename (non-existent path in WINGS_AFFECTED_FILES) triggers conservative full run.
    let deleted_path = proj.join("src/deleted_or_renamed.wings");
    let aff_del = run_wings_test(
        &proj,
        &warm_cache,
        true,
        Some(deleted_path.to_str().unwrap()),
        &[],
    );
    assert!(aff_del.status.success());
    assert!(
        String::from_utf8_lossy(&aff_del.stdout).contains("conservative full run"),
        "expected conservative full run on deletion/rename: {}",
        String::from_utf8_lossy(&aff_del.stdout)
    );

    // 6. Incomplete dependency graph (broken import) triggers conservative full run and fails.
    let unrelated_path = proj.join("src/unrelated_test.wings");
    fs::write(
        &unrelated_path,
        "import \"./missing_dep\" { nope }\ntest \"u\" { true }\n",
    )
    .unwrap();
    let aff_incomplete = run_wings_test(
        &proj,
        &warm_cache,
        true,
        Some(leaf_path.to_str().unwrap()),
        &[],
    );
    assert!(!aff_incomplete.status.success());
    assert!(
        String::from_utf8_lossy(&aff_incomplete.stdout)
            .contains("incomplete local dependency graph"),
        "expected conservative fallback on incomplete dep graph: {}",
        String::from_utf8_lossy(&aff_incomplete.stdout)
    );
}
