use std::fs;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::json;

static NEXT: AtomicU64 = AtomicU64::new(0);

struct Project(std::path::PathBuf);

impl Project {
    fn new(name: &str, entry: &str, manifest: serde_json::Value) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-explain-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        fs::write(path.join("wings.json"), manifest.to_string()).unwrap();
        fs::write(path.join(entry), "").unwrap();
        Self(path)
    }

    fn source(&self, entry: &str, text: &str) {
        fs::write(self.0.join(entry), text).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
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

fn app_manifest(extra: serde_json::Value) -> serde_json::Value {
    let mut manifest = json!({
        "name": "app",
        "kind": "app",
        "wings": env!("CARGO_PKG_VERSION"),
        "entry": "main.wings",
        "start": "Main"
    });
    if let (Some(target), Some(extra)) = (manifest.as_object_mut(), extra.as_object()) {
        target.extend(extra.clone());
    }
    manifest
}

const APP_SOURCE: &str = r#"
pub actor Exported {
    pub on ping -> int => 1
}

actor Unused {
    state pending: req? = null
    on start { pending = hostcall_async("io.store", b"", 1s, then: done) }
    on reply done(id: req, res: Reply<bytes>) {}
}

actor Child {
    pub on ping {}
}

actor Main {
    state exported: pid<Exported>? = null
    pub on lookup(key: int) -> pid<Exported>? => exported
    pub on start -> int {
        let child = spawn Child()
        child.tell(ping)
        exported = spawn Exported()
        1
    }
}
"#;

fn app_project() -> Project {
    let project = Project::new(
        "app",
        "main.wings",
        app_manifest(json!({
            "rpc": ["start"],
            "http_route": "lookup:Exported:ping"
        })),
    );
    project.source("main.wings", APP_SOURCE);
    project
}

fn assert_success(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {stderr}"
    );
    stdout
}

#[test]
fn build_app_explain_lists_retention_reasons_capabilities_and_routes() {
    let project = app_project();
    let output = project.run(&["build-app", "--explain", "-o", "out"]);
    let stdout = assert_success(&output);
    for expected in [
        "entry: Main",
        "exports: Exported, Main",
        "actor Main\n    reason: entry Main\n    capabilities: none",
        "actor Child\n    reason: entry Main -> Child (actor reference)\n    capabilities: none",
        "actor Exported\n    reason: export Exported\n    capabilities: none",
        "trimmed:\n  actor Unused\n    reason: not reachable from the entry or exports\n    capabilities: async io.store",
        "rpc: start",
        "http_route: lookup:Exported:ping",
    ] {
        assert!(
            stdout.contains(expected),
            "missing {expected:?} in:\n{stdout}"
        );
    }
    assert!(!stdout.contains("linked drivers:"), "{stdout}");
    let bundle: serde_json::Value =
        serde_json::from_slice(&fs::read(project.0.join("out/manifest.json")).unwrap()).unwrap();
    let names: Vec<_> = bundle["actors"]
        .as_array()
        .unwrap()
        .iter()
        .map(|actor| actor["process"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"Main") && names.contains(&"Child") && names.contains(&"Exported"));
    assert!(!names.contains(&"Unused"), "{names:?}");
}

#[test]
fn build_app_explain_matches_between_first_build_and_cache_hit() {
    let project = app_project();
    let first = project.run(&["build-app", "--explain", "-o", "first"]);
    let second = project.run(&["build-app", "--explain", "-o", "second"]);
    let first = assert_success(&first);
    let second = assert_success(&second);
    let explanation = |stdout: &str| stdout.split_once('\n').unwrap().1.to_string();
    assert_eq!(explanation(&first), explanation(&second));
    assert_eq!(
        fs::read(project.0.join("first/manifest.json")).unwrap(),
        fs::read(project.0.join("second/manifest.json")).unwrap()
    );
    assert!(
        fs::read_dir(project.0.join("cache/builds"))
            .unwrap()
            .next()
            .is_some()
    );
}

#[test]
fn build_explain_without_entry_matches_implicit_bundle_entry_and_exports() {
    let directory = std::env::temp_dir().join(format!(
        "wings-explain-loose-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&directory).unwrap();

    // Case 1: no Main actor -> selects last item (B) and implicitly exports it.
    let source_no_main = directory.join("loose.wings");
    fs::write(
        &source_no_main,
        "actor A { on ping {} }\nactor B { on pong {} }\n",
    )
    .unwrap();
    let out_no_main = directory.join("out-no-main");
    let output = Command::new(env!("CARGO_BIN_EXE_wings"))
        .args([
            "build-app",
            "--explain",
            source_no_main.to_str().unwrap(),
            "-o",
            out_no_main.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stdout = assert_success(&output);
    let bundle: serde_json::Value =
        serde_json::from_slice(&fs::read(out_no_main.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(bundle["entry"], "B");
    assert_eq!(bundle["exports"], json!([["B", "B"]]));
    assert!(stdout.contains("entry: B\n"), "{stdout}");
    assert!(stdout.contains("exports: B\n"), "{stdout}");
    assert!(
        stdout.contains("note: no configured start; all actors and supervisors are retained"),
        "{stdout}"
    );
    assert!(
        stdout.contains("reason: no configured start; all actors and supervisors are retained")
    );
    assert!(stdout.contains("trimmed:\n  none"), "{stdout}");

    // Case 2: Main actor present (even not last) -> prefers Main and exports it.
    let source_with_main = directory.join("with_main.wings");
    fs::write(
        &source_with_main,
        "actor Main { on ping {} }\nactor Worker { on pong {} }\n",
    )
    .unwrap();
    let out_with_main = directory.join("out-with-main");
    let output = Command::new(env!("CARGO_BIN_EXE_wings"))
        .args([
            "build-app",
            "--explain",
            source_with_main.to_str().unwrap(),
            "-o",
            out_with_main.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    let stdout = assert_success(&output);
    let bundle: serde_json::Value =
        serde_json::from_slice(&fs::read(out_with_main.join("manifest.json")).unwrap()).unwrap();
    let _ = fs::remove_dir_all(&directory);
    assert_eq!(bundle["entry"], "Main");
    assert_eq!(bundle["exports"], json!([["Main", "Main"]]));
    assert!(stdout.contains("entry: Main\n"), "{stdout}");
    assert!(stdout.contains("exports: Main\n"), "{stdout}");
    assert!(stdout.contains("trimmed:\n  none"), "{stdout}");
}

#[test]
fn build_explain_lists_linked_drivers_only_for_executables() {
    let project = app_project();
    let result = wings_sema::module::analyze_input(&project.0, false);
    let analysis = result.analysis.expect("analysis");
    let app = wings_compiler::explain_build(&analysis, "build-app", None).unwrap();
    assert!(!app.contains("linked drivers:"), "{app}");
    let exe = wings_compiler::explain_build(&analysis, "build-exe", None).unwrap();
    assert!(exe.contains("linked drivers: none"), "{exe}");
    let http =
        wings_compiler::explain_build(&analysis, "build-exe", Some(wings_compiler::Listener::Http))
            .unwrap();
    assert!(http.contains("linked drivers: http\n"), "{http}");
}

#[test]
fn build_explain_maps_capabilities_to_drivers_without_enabling_listeners() {
    let project = Project::new("drivers", "main.wings", app_manifest(json!({})));
    project.source(
        "main.wings",
        r#"
actor Main {
    state pending: req? = null
    pub on start {
        let _ = hostcall("clock.now_ms", b"", 1s)
        pending = hostcall_async("io.tcp", b"", 1s, then: done)
    }
    on reply done(id: req, res: Reply<bytes>) {}
}
"#,
    );
    let result = wings_sema::module::analyze_input(&project.0, false);
    let analysis = result.analysis.expect("analysis");
    let output = wings_compiler::explain_build(&analysis, "build-exe", None).unwrap();
    assert!(
        output.contains("capabilities: sync clock.now_ms, async io.tcp"),
        "{output}"
    );
    assert!(
        output.contains("linked drivers: clock, outbound"),
        "{output}"
    );
    assert!(
        !output.contains("linked drivers: clock, outbound, http"),
        "{output}"
    );
}

#[test]
fn explain_flag_is_only_accepted_for_application_builds() {
    let project = app_project();
    let output = project.run(&["build", "--explain"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("Usage: wings"));
}
