use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wings-cli-pkg-{label}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn wings() -> Command {
    Command::new(env!("CARGO_BIN_EXE_wings"))
}

#[test]
fn init_app_lib_local_template_and_add_dependency_workflow() {
    let tmp = TempDir::new("workflow");
    let root = tmp.path();

    // 1. Initialize an app project and check it compiles cleanly via `wings check`.
    let app_dir = root.join("my_app");
    let out = wings()
        .args(["init", app_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init app failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(app_dir.join("wings.json").is_file());
    assert!(app_dir.join("src/main.wings").is_file());
    assert!(app_dir.join("README.md").is_file());
    assert!(app_dir.join(".gitignore").is_file());

    let check_app = wings()
        .args(["check", app_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        check_app.status.success(),
        "check app failed: {}",
        String::from_utf8_lossy(&check_app.stderr)
    );

    // 2. Re-initializing a non-empty directory fails cleanly.
    let retry = wings()
        .args(["init", app_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!retry.status.success());
    assert!(
        String::from_utf8_lossy(&retry.stderr).contains("must be an empty directory"),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );

    // 3. Initialize a library project.
    let lib_dir = root.join("my_lib");
    let out = wings()
        .args(["init", "--template", "lib", lib_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "init lib failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(lib_dir.join("src/lib.wings").is_file());

    // 4. Add the local library dependency into the app via `wings add`.
    let add_ok = wings()
        .current_dir(&app_dir)
        .args(["add", "mylib", "../my_lib"])
        .output()
        .unwrap();
    assert!(
        add_ok.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add_ok.stderr)
    );
    let manifest_text = fs::read_to_string(app_dir.join("wings.json")).unwrap();
    assert!(manifest_text.contains("\"mylib\""));

    // Duplicate alias rejected.
    let add_dup = wings()
        .current_dir(&app_dir)
        .args(["add", "mylib", "../my_lib"])
        .output()
        .unwrap();
    assert!(!add_dup.status.success());
    assert!(String::from_utf8_lossy(&add_dup.stderr).contains("already exists"));

    // 5. Initialize from an explicit local template directory.
    let tpl_dir = root.join("custom_tpl");
    fs::create_dir_all(&tpl_dir).unwrap();
    fs::write(
        tpl_dir.join("main.wings"),
        "actor Main {\n  pub on ping() -> int { 99 }\n}\n",
    )
    .unwrap();
    fs::write(tpl_dir.join("README.md"), "# Custom\n").unwrap();

    let custom_dir = root.join("from_tpl");
    let tpl_out = wings()
        .args([
            "init",
            "--template",
            tpl_dir.to_str().unwrap(),
            custom_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        tpl_out.status.success(),
        "init custom template failed: {}",
        String::from_utf8_lossy(&tpl_out.stderr)
    );
    assert!(
        fs::read_to_string(custom_dir.join("src/main.wings"))
            .unwrap()
            .contains("99")
    );

    // Unknown bare template name rejected.
    let bad_tpl = wings()
        .args([
            "init",
            "--template",
            "nonexistent",
            root.join("bad_proj").to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!bad_tpl.status.success());
}

#[test]
fn fmt_check_capabilities_explain_and_cached_build_cli_paths() {
    let tmp = TempDir::new("cli-extra");
    let root = tmp.path();
    let cache_dir = root.join("cache");
    let app_dir = root.join("svc");

    let init = wings()
        .args(["init", app_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(init.status.success());

    // Unformatted file fails `fmt --check`, then succeeds after `fmt`.
    let main_file = app_dir.join("src/main.wings");
    let original = fs::read_to_string(&main_file).unwrap();
    let messy = original.replace(" -> ", "->");
    fs::write(&main_file, &messy).unwrap();

    let fmt_check_fail = wings()
        .args(["fmt", app_dir.to_str().unwrap(), "--check"])
        .output()
        .unwrap();
    assert!(!fmt_check_fail.status.success());

    let fmt_apply = wings()
        .args(["fmt", app_dir.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        fmt_apply.status.success(),
        "{}",
        String::from_utf8_lossy(&fmt_apply.stderr)
    );

    let fmt_check_ok = wings()
        .args(["fmt", app_dir.to_str().unwrap(), "--check"])
        .output()
        .unwrap();
    assert!(fmt_check_ok.status.success());

    // `wings check --capabilities` and `wings build-app --explain`.
    let cap_out = wings()
        .args(["check", app_dir.to_str().unwrap(), "--capabilities"])
        .output()
        .unwrap();
    assert!(
        cap_out.status.success(),
        "{}",
        String::from_utf8_lossy(&cap_out.stderr)
    );

    let explain_dir = root.join("explain-out");
    let explain_out = wings()
        .args([
            "build-app",
            app_dir.to_str().unwrap(),
            "--explain",
            "-o",
            explain_dir.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        explain_out.status.success(),
        "{}",
        String::from_utf8_lossy(&explain_out.stderr)
    );
    let explain_stdout = String::from_utf8_lossy(&explain_out.stdout);
    assert!(explain_stdout.contains("entry: Main"), "{explain_stdout}");
    assert!(explain_stdout.contains("retained:"), "{explain_stdout}");

    // Two `wings build-app` calls sharing an isolated WINGS_CACHE_DIR exercise cache populate + hit.
    let out1 = root.join("artifact1");
    let out2 = root.join("artifact2");
    for out_dir in [&out1, &out2] {
        let built = wings()
            .env("WINGS_CACHE_DIR", &cache_dir)
            .args([
                "build-app",
                app_dir.to_str().unwrap(),
                "-o",
                out_dir.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            built.status.success(),
            "build-app failed: {}",
            String::from_utf8_lossy(&built.stderr)
        );
        assert!(out_dir.join("manifest.json").is_file());
        assert!(out_dir.join("program.o").is_file());
    }
    assert_eq!(
        fs::read(out1.join("manifest.json")).unwrap(),
        fs::read(out2.join("manifest.json")).unwrap()
    );
    assert!(cache_dir.join("builds").is_dir());
}
