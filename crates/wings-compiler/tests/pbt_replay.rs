use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn wings_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_wings"))
}

fn ensure_matching_runtime() -> bool {
    let runtime = wings_bin().with_file_name("wings-runtime");
    runtime.is_file()
}

#[test]
fn pbt_shrink_replay_divergence_and_fix_roundtrip() {
    if !ensure_matching_runtime() {
        panic!("wings-runtime binary must be built alongside wings for replay tests");
    }
    let root = repo_root();
    let pbt_path = root.join("examples/standard/pbt.wings");
    let temp = tempfile::tempdir().unwrap();
    let cache_dir = temp.path().join("cache");
    let replay_dir = temp.path().join("replays");
    let test_file = temp.path().join("pbt_buggy.wings");

    // When test_replay_input() is non-empty, pass an unrelated seed (999999) and steps=1
    // so replay proves it uses saved shrunk_events while reusing the cached native artifact.
    let buggy_src = format!(
        r#"import "{pbt}" {{
  run_or_replay_group, decode_replay_actions
}}

test "stale group id shrinks and replays" {{
  let replay_in = test_replay_input()
  let err = if replay_in != "" {{
    let saved = decode_replay_actions(replay_in)
    if saved == null {{ fail("missing saved replay events") }}
    run_or_replay_group(999999, replay_in, 1, true, ["io.test:ok"])
  }} else {{
    run_or_replay_group(test_seed(), replay_in, 40, true, ["io.test:ok"])
  }}
  assert_eq(err, "")
}}
"#,
        pbt = pbt_path.display()
    );
    fs::write(&test_file, &buggy_src).unwrap();

    // 1. Run buggy test with a seed that triggers invariant:stale_group_id_accepted
    let fail_run = Command::new(wings_bin())
        .args(["test", test_file.to_str().unwrap(), "--seed", "4"])
        .env("WINGS_CACHE_DIR", &cache_dir)
        .env("WINGS_REPLAY_DIR", &replay_dir)
        .output()
        .unwrap();
    assert!(
        !fail_run.status.success(),
        "expected buggy PBT test to fail: stdout={} stderr={}",
        String::from_utf8_lossy(&fail_run.stdout),
        String::from_utf8_lossy(&fail_run.stderr)
    );
    let fail_stderr = String::from_utf8_lossy(&fail_run.stderr);
    assert!(
        fail_stderr.contains("invariant:stale_group_id_accepted"),
        "expected stale group_id invariant in stderr: {fail_stderr}"
    );

    // Locate saved replay JSON
    let mut replay_files: Vec<PathBuf> = fs::read_dir(&replay_dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    replay_files.sort();
    assert_eq!(replay_files.len(), 1, "expected one replay record");
    let replay_file = &replay_files[0];

    let record: Value = serde_json::from_str(&fs::read_to_string(replay_file).unwrap()).unwrap();
    assert_eq!(
        record["invariant"].as_str(),
        Some("invariant:stale_group_id_accepted")
    );
    let shrunk = record["shrunk_events"]
        .as_array()
        .expect("shrunk_events array must be saved");
    assert!(
        !shrunk.is_empty() && shrunk.len() < 40,
        "expected shrunk_events to be strictly smaller than 40 generated steps, got {}",
        shrunk.len()
    );
    assert_eq!(record["host_results"], serde_json::json!(["io.test:ok"]));

    // 2. Replay uses saved shrunk_events (and hits the warm artifact cache)
    let replay_repro = Command::new(wings_bin())
        .args(["test", "--replay", replay_file.to_str().unwrap()])
        .env("WINGS_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(
        !replay_repro.status.success(),
        "expected replay to reproduce failure"
    );
    let repro_stderr = String::from_utf8_lossy(&replay_repro.stderr);
    assert!(
        repro_stderr.contains("replay reproduced")
            && repro_stderr.contains("invariant:stale_group_id_accepted"),
        "expected replay reproduction message: {repro_stderr}"
    );

    // 3. Inject a different error (minimal source without importing pbt.wings) to verify divergence reporting
    let diverged_src = r#"test "stale group id shrinks and replays" {
  let _ = test_seed()
  let _ = test_replay_input()
  assert_eq("invariant:different_error", "")
}
"#;
    fs::write(&test_file, diverged_src).unwrap();

    let replay_diverged = Command::new(wings_bin())
        .args(["test", "--replay", replay_file.to_str().unwrap()])
        .env("WINGS_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(!replay_diverged.status.success());
    let div_stderr = String::from_utf8_lossy(&replay_diverged.stderr);
    assert!(
        div_stderr.contains("replay diverged") && div_stderr.contains("invariant:different_error"),
        "expected explicit divergence report: {div_stderr}"
    );

    // 4. Fix the bug (allow_stale_bug = false) and confirm the same counterexample now passes
    let fixed_src = format!(
        r#"import "{pbt}" {{
  run_or_replay_group
}}

test "stale group id shrinks and replays" {{
  let err = run_or_replay_group(test_seed(), test_replay_input(), 40, false, ["io.test:ok"])
  assert_eq(err, "")
}}
"#,
        pbt = pbt_path.display()
    );
    fs::write(&test_file, &fixed_src).unwrap();

    let replay_fixed = Command::new(wings_bin())
        .args(["test", "--replay", replay_file.to_str().unwrap()])
        .env("WINGS_CACHE_DIR", &cache_dir)
        .output()
        .unwrap();
    assert!(
        replay_fixed.status.success(),
        "expected fixed replay to pass: stdout={} stderr={}",
        String::from_utf8_lossy(&replay_fixed.stdout),
        String::from_utf8_lossy(&replay_fixed.stderr)
    );
    let fixed_stdout = String::from_utf8_lossy(&replay_fixed.stdout);
    assert!(
        fixed_stdout.contains("ok (fixed)"),
        "expected ok (fixed) output: {fixed_stdout}"
    );
}
