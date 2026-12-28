use std::ffi::OsStr;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use wings_sema::project::{Dependency, Manifest, PackageKind};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn cli(&self, directory: &str, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_wings"))
            .current_dir(self.0.join(directory))
            .args(args)
            .output()
            .unwrap()
    }

    fn success(&self, directory: &str, args: &[&str]) {
        let result = self.cli(directory, args);
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    fn new() -> Self {
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "wings-compiler-modules-{}-{}",
            std::process::id(),
            id
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(args: &[&OsStr]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_wings"))
        .args(args)
        .output()
        .expect("run wings")
}

fn app(entry: &str) -> Manifest {
    let mut manifest = Manifest::new("test".into(), PackageKind::App);
    manifest.entry = entry.into();
    manifest
}

#[test]
fn embedded_templates_are_checkable_and_never_overwrite_files() {
    let dir = TempDir::new();
    let template = dir.0.join("template");
    fs::create_dir(&template).unwrap();
    fs::write(
        template.join("main.wings"),
        "actor Main { on ping -> int => 1 }",
    )
    .unwrap();
    fs::write(template.join("README.md"), "Local API").unwrap();
    fs::write(template.join("install.sh"), "exit 1").unwrap();
    for (name, args) in [
        ("app", &["init", "app"][..]),
        ("library", &["init", "library", "--lib"]),
        ("web", &["init", "web", "--template", "./template"]),
    ] {
        dir.success(".", args);
        let root = dir.0.join(name);
        let manifest = Manifest::read(&root.join("wings.json")).unwrap();
        assert_eq!(manifest.name, name);
        assert_eq!(manifest.wings, env!("CARGO_PKG_VERSION"));
        assert_eq!(manifest.kind == PackageKind::Lib, name == "library");
        for file in ["README.md", ".gitignore", manifest.entry.to_str().unwrap()] {
            assert!(root.join(file).is_file());
        }
        dir.success(name, &["check"]);
        let entry = root.join(manifest.entry);
        fs::write(&entry, "keep this").unwrap();
        assert!(!dir.cli(".", args).status.success());
        assert_eq!(fs::read_to_string(entry).unwrap(), "keep this");
    }
    assert!(
        !dir.cli(".", &["init", "other", "--template", "bad"])
            .status
            .success()
    );
    assert!(!dir.0.join("other").exists());
    assert!(!dir.0.join("web/install.sh").exists());
    fs::remove_file(template.join("README.md")).unwrap();
    std::os::unix::fs::symlink("main.wings", template.join("README.md")).unwrap();
    assert!(
        !dir.cli(".", &["init", "unsafe", "--template", "./template"])
            .status
            .success()
    );
    assert!(!dir.0.join("unsafe").exists());
}

#[test]
fn local_packages_scope_aliases_and_validate_changes_before_writing() {
    let dir = TempDir::new();
    dir.success(".", &["init", "service"]);
    for name in ["codec", "library", "other"] {
        dir.success(".", &["init", name, "--lib"]);
    }
    dir.success("library", &["add", "math", "../codec"]);
    dir.success("service", &["add", "tools", "../library"]);
    dir.success("service", &["add", "math", "../other"]);
    fs::write(
        dir.0.join("other/src/lib.wings"),
        "pub fn extra() -> int => 1",
    )
    .unwrap();
    fs::write(
        dir.0.join("library/src/lib.wings"),
        "import \"@math\" { twice }\npub fn scale(value: int) -> int => twice(value)",
    )
    .unwrap();
    let entry = dir.0.join("service/src/main.wings");
    fs::write(&entry, "import \"@tools\" { scale }\nimport \"@math\" { extra }\nactor Main { on result -> int => scale(20) + extra() }").unwrap();
    dir.success("service", &["check"]);
    dir.success("service", &["build"]);
    assert!(dir.0.join("service/target/actor/manifest.json").is_file());
    for (name, path) in [
        ("math", "../other"),
        ("bad", "../missing"),
        ("loop", "../library"),
        ("app", "../service"),
        ("!", "../other"),
    ] {
        let manifest = dir.0.join("library/wings.json");
        let before = fs::read(&manifest).unwrap();
        assert!(!dir.cli("library", &["add", name, path]).status.success());
        assert_eq!(fs::read(manifest).unwrap(), before);
    }
    for spec in ["@codec", "@tools/src/lib", "../../codec/src/lib"] {
        fs::write(
            &entry,
            format!("import \"{spec}\" {{ twice }}\nactor Main {{ on get -> int => twice(2) }}"),
        )
        .unwrap();
        let result = dir.cli("service", &["check"]);
        assert!(String::from_utf8_lossy(&result.stderr).contains("M011"));
    }
    assert!(!dir.cli("library", &["build-app"]).status.success());
}

#[test]
fn package_exports_and_actor_reachability_are_independent_of_grants() {
    let dir = TempDir::new();
    dir.success(".", &["init", "service"]);
    let service_manifest_path = dir.0.join("service/wings.json");
    let mut service_manifest = Manifest::read(&service_manifest_path).unwrap();
    service_manifest.rpc = None;
    fs::write(&service_manifest_path, service_manifest.encode().unwrap()).unwrap();
    dir.success(".", &["init", "net", "--lib"]);
    dir.success("service", &["add", "net", "../net"]);
    let path = dir.0.join("net/wings.json");
    let mut manifest = Manifest::read(&path).unwrap();
    manifest
        .exports
        .insert("protocol".into(), "src/protocol.wings".into());
    fs::write(&path, manifest.encode().unwrap()).unwrap();
    fs::write(
        dir.0.join("net/src/protocol.wings"),
        "pub fn size() -> int => 42",
    )
    .unwrap();
    fs::write(
        dir.0.join("net/src/lib.wings"),
        r#"pub import "./protocol" { size }
        pub actor Client { on read -> bytes => hostcall("clock.now_ms", b"", 1s) }"#,
    )
    .unwrap();
    let entry = dir.0.join("service/src/main.wings");
    fs::write(
        &entry,
        "import \"@net/protocol\" { size } actor Main { on get -> int => size() }",
    )
    .unwrap();
    dir.success("service", &["check"]);
    let capabilities = dir.cli("net", &["check", "--capabilities"]);
    assert!(capabilities.status.success());
    assert!(
        String::from_utf8_lossy(&capabilities.stdout).contains("Client requires sync clock.now_ms"),
        "{}",
        String::from_utf8_lossy(&capabilities.stdout)
    );
    fs::write(
        &entry,
        "import \"@net\" { size } actor Main { on get -> int => size() }",
    )
    .unwrap();
    dir.success("service", &["check"]);
    let capabilities = dir.cli("service", &["check", "--capabilities"]);
    assert!(capabilities.status.success());
    assert!(
        String::from_utf8_lossy(&capabilities.stdout).contains("no host capabilities"),
        "{}",
        String::from_utf8_lossy(&capabilities.stdout)
    );
    dir.success("service", &["build-app"]);
    let bundle = |name: &str| -> serde_json::Value {
        serde_json::from_reader(
            fs::File::open(
                dir.0
                    .join("service/target")
                    .join(name)
                    .join("manifest.json"),
            )
            .unwrap(),
        )
        .unwrap()
    };
    assert_eq!(bundle("app")["actors"].as_array().unwrap().len(), 1);
    fs::write(
        &entry,
        "import \"@net\" { Client } actor Main { on start { let child = spawn Client() } }",
    )
    .unwrap();
    let built = dir.cli("service", &["build-app", "-o", "target/client"]);
    assert!(
        built.status.success(),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    assert!(
        String::from_utf8_lossy(&built.stderr).contains("Client requires sync clock.now_ms"),
        "{}",
        String::from_utf8_lossy(&built.stderr)
    );
    let actors = bundle("client");
    let actors = actors["actors"].as_array().unwrap();
    assert_eq!(actors.len(), 2);
    assert_eq!(
        actors
            .iter()
            .filter(|actor| actor["capabilities"]
                .as_array()
                .is_some_and(|caps| !caps.is_empty()))
            .count(),
        1
    );
}

#[test]
fn library_entry_must_expose_types_used_by_public_signatures() {
    let dir = TempDir::new();
    dir.success(".", &["init", "store", "--lib"]);
    let source = dir.0.join("store/src");
    fs::write(source.join("rows.wings"), "pub struct Row { id: int }").unwrap();
    for api in [
        "pub fn id(row: Row) -> int => row.id",
        "pub enum Result { Found(Row), Missing }",
        "pub struct Page { items: [Row] }",
        "pub actor Store { on get -> Row => Row { id: 1 } }",
    ] {
        let entry = source.join("lib.wings");
        let text = format!("import \"./rows\" {{ Row }}\n{api}");
        fs::write(&entry, &text).unwrap();
        let failed = wings_compiler::check_file(&dir.0.join("store"));
        let error = failed
            .diagnostics
            .iter()
            .find(|error| error.diagnostic.code == "M012")
            .unwrap_or_else(|| panic!("{:?}", failed.diagnostics));
        let span = error.diagnostic.span;
        assert_eq!(&text[span.start..span.end], "Row");
        fs::write(entry, format!("pub {text}")).unwrap();
        dir.success("store", &["check"]);
    }
    fs::write(source.join("lib.wings"), "struct Data { id: int } pub actor Store { state data = Data { id: 1 } on read -> int => data.id }").unwrap();
    dir.success("store", &["check"]);
}

#[test]
fn configured_start_selects_a_local_parameterless_actor() {
    let dir = TempDir::new();
    dir.success(".", &["init", "."]);
    let entry = dir.0.join("src/main.wings");
    fs::write(
        &entry,
        "actor Registry { on get -> int => 1 }\nactor Main { on get -> int => 2 }",
    )
    .unwrap();
    let mut manifest = app("src/main.wings");
    manifest.start = Some("Registry".into());
    fs::write(dir.0.join("wings.json"), manifest.encode().unwrap()).unwrap();
    dir.success(".", &["build-app"]);
    let bundle: serde_json::Value =
        serde_json::from_reader(fs::File::open(dir.0.join("target/app/manifest.json")).unwrap())
            .unwrap();
    assert_eq!(bundle["entry"], "Registry");
    fs::write(
        &entry,
        "actor Registry(value: int) { on get -> int => value }",
    )
    .unwrap();
    assert!(!dir.cli(".", &["check"]).status.success());
    manifest.wings = "9.9.9".into();
    let wrong = serde_json::to_vec(&manifest).unwrap();
    fs::write(dir.0.join("wings.json"), wrong).unwrap();
    let result = dir.cli(".", &["check"]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("requires Wings 9.9.9"));
}

#[test]
fn standalone_link_failure_cleans_up_and_preserves_existing_output() {
    let dir = TempDir::new();
    fs::write(
        dir.0.join("wings.json"),
        app("main.wings").encode().unwrap(),
    )
    .unwrap();
    fs::write(
        dir.0.join("main.wings"),
        "actor Main { on get -> int => 7 }",
    )
    .unwrap();
    let build = || {
        Command::new(env!("CARGO_BIN_EXE_wings"))
            .current_dir(&dir.0)
            .env("WINGS_RUNTIME_LIB", "main.wings")
            .env("CC", "/usr/bin/false")
            .args(["build-exe", "wings.json", "-o", "app"])
            .output()
            .unwrap()
    };
    let result = build();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("host link failed"));
    assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 2);
    let output = dir.0.join("app");
    fs::write(&output, "old").unwrap();
    let result = build();
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("output already exists"));
    assert_eq!(fs::read_to_string(output).unwrap(), "old");
}

#[test]
fn project_inputs_resolve_local_packages_and_report_bad_manifests() {
    let dir = TempDir::new();
    let entry = dir.0.join("src/main.wings");
    let manifest = dir.0.join("wings.json");
    fs::create_dir(dir.0.join("src")).unwrap();
    let mut service = app("src/main.wings");
    service.dependencies.insert(
        "math".into(),
        Dependency::Local {
            path: "math".into(),
        },
    );
    fs::write(&manifest, service.encode().unwrap()).unwrap();
    fs::create_dir_all(dir.0.join("math/src")).unwrap();
    let library = Manifest::new("arithmetic".into(), PackageKind::Lib);
    fs::write(dir.0.join("math/wings.json"), library.encode().unwrap()).unwrap();
    fs::write(
        dir.0.join("math/src/lib.wings"),
        "pub fn square(x: int) -> int => x * x",
    )
    .unwrap();
    fs::write(
        &entry,
        "import \"@math\" { square }\nactor Main { on run -> int => square(4) }",
    )
    .unwrap();
    for path in [&dir.0, &manifest, &entry] {
        let result = run_cli(&[OsStr::new("check"), path.as_os_str()]);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let nested = Command::new(env!("CARGO_BIN_EXE_wings"))
        .current_dir(dir.0.join("src"))
        .args(["check", "main.wings"])
        .output()
        .unwrap();
    assert!(
        nested.status.success(),
        "{}",
        String::from_utf8_lossy(&nested.stderr)
    );
    let bundle = dir.0.join("bundle");
    let result = run_cli(&[
        OsStr::new("build-app"),
        dir.0.as_os_str(),
        OsStr::new("-o"),
        bundle.as_os_str(),
    ]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(bundle.join("manifest.json").is_file());
    fs::write(&manifest, app("src/main.wings").encode().unwrap()).unwrap();
    let result = run_cli(&[OsStr::new("check"), dir.0.as_os_str()]);
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("M011"));
    for invalid in [
        r#"{"entry":"/absolute.wings"}"#,
        r#"{"entry":"main.wings","typo":true}"#,
        "{",
    ] {
        fs::write(&manifest, invalid).unwrap();
        let result = run_cli(&[OsStr::new("check"), dir.0.as_os_str()]);
        assert_eq!(result.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&result.stderr).contains("wings.json"));
    }
}

#[test]
fn cli_check_and_build_app_succeed_across_multiple_files() {
    let dir = TempDir::new();
    let types_path = dir.0.join("types.wings");
    let worker_path = dir.0.join("worker.wings");
    let main_path = dir.0.join("main.wings");
    let bundle_dir = dir.0.join("bundle");

    fs::write(
        &types_path,
        r#"
pub struct Job { id: int, weight: int }
pub enum Outcome { Done(int), Skipped }
"#,
    )
    .unwrap();
    fs::write(
        &worker_path,
        r#"
import "./types" { Job, Outcome }

pub actor Worker {
    pub on run(job: Job) -> Outcome {
        if job.weight > 0 {
            Outcome::Done(job.id + job.weight)
        } else {
            Outcome::Skipped
        }
    }
}
"#,
    )
    .unwrap();
    fs::write(
        &main_path,
        r#"
import "./types" { Job, Outcome }
import "./worker" { Worker }

actor Coordinator {
    state worker: pid<Worker>? = null
    state total: int = 0

    on start {
        worker = spawn Worker()
    }

    on submit(id: int, weight: int) {
        if let w = worker {
            let _ = w.ask(run(Job { id: id, weight: weight }), timeout: 1s, then: on_done)
        }
    }

    on reply on_done(id: req, res: Reply<Outcome>) {
        match res {
            Reply::Ok(outcome) => {
                match outcome {
                    Outcome::Done(score) => {
                        total = total + score
                    }
                    Outcome::Skipped => {}
                }
            }
            _ => {}
        }
    }

    on read -> int => total
}
"#,
    )
    .unwrap();

    let check_out = run_cli(&[OsStr::new("check"), main_path.as_os_str()]);
    assert!(
        check_out.status.success(),
        "check failed: {}",
        String::from_utf8_lossy(&check_out.stderr)
    );

    let build_out = run_cli(&[
        OsStr::new("build-app"),
        main_path.as_os_str(),
        OsStr::new("-o"),
        bundle_dir.as_os_str(),
    ]);
    assert!(
        build_out.status.success(),
        "build-app failed: {}",
        String::from_utf8_lossy(&build_out.stderr)
    );

    let bundle_json =
        fs::read_to_string(bundle_dir.join("manifest.json")).expect("read manifest.json");
    assert!(bundle_json.contains("\"Worker\""), "{bundle_json}");
    assert!(bundle_json.contains("\"Coordinator\""), "{bundle_json}");
}

#[test]
fn cli_check_reports_private_import_with_file_and_code() {
    let dir = TempDir::new();
    let types_path = dir.0.join("types.wings");
    let main_path = dir.0.join("main.wings");

    fs::write(&types_path, "struct Hidden { x: int }\n").unwrap();
    fs::write(
        &main_path,
        "import \"./types\" { Hidden }\nactor Main { on ping { } }\n",
    )
    .unwrap();

    let out = run_cli(&[OsStr::new("check"), main_path.as_os_str()]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("error[M005]"), "{stderr}");
    assert!(stderr.contains("Hidden"), "{stderr}");
}

#[test]
fn cli_build_app_compiles_imported_top_level_pub_fn() {
    let dir = TempDir::new();
    let math_path = dir.0.join("math.wings");
    let main_path = dir.0.join("main.wings");
    let bundle_dir = dir.0.join("bundle");

    fs::write(
        &math_path,
        r#"
fn scale(x: int) -> int => x * 3

pub fn score(a: int, b: int) -> int => scale(a) + b
"#,
    )
    .unwrap();
    fs::write(
        &main_path,
        r#"
import "./math" { score }

actor Scorer {
    state total: int = 0

    on add(a: int, b: int) -> int {
        total = total + score(a, b)
        total
    }
}
"#,
    )
    .unwrap();

    let out = run_cli(&[
        OsStr::new("build-app"),
        main_path.as_os_str(),
        OsStr::new("-o"),
        bundle_dir.as_os_str(),
    ]);
    assert!(
        out.status.success(),
        "build-app failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let bundle_json =
        fs::read_to_string(bundle_dir.join("manifest.json")).expect("read manifest.json");
    assert!(bundle_json.contains("\"Scorer\""), "{bundle_json}");
}

#[test]
fn check_file_reports_missing_imports_and_import_cycles() {
    let dir = TempDir::new();
    let missing_path = dir.0.join("missing-import.wings");
    fs::write(
        &missing_path,
        "import \"./nope\" { Thing }\nactor M { on ping { } }\n",
    )
    .unwrap();
    let result = wings_compiler::check_file(&missing_path);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|entry| entry.diagnostic.code == "M002"),
        "{:?}",
        result.diagnostics
    );
    let rendered = wings_compiler::render_module_diagnostics(&result);
    assert!(
        rendered.contains("missing-import.wings:1:8: error[M002]"),
        "{rendered}"
    );

    let cycle_a = dir.0.join("cyca.wings");
    let cycle_b = dir.0.join("cycb.wings");
    fs::write(
        &cycle_a,
        "import \"./cycb\" { B }\npub actor A { on ping { } }\n",
    )
    .unwrap();
    fs::write(
        &cycle_b,
        "import \"./cyca\" { A }\npub actor B { on ping { } }\n",
    )
    .unwrap();
    let result = wings_compiler::check_file(&cycle_a);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|entry| entry.diagnostic.code == "M003"),
        "{:?}",
        result.diagnostics
    );
    let rendered = wings_compiler::render_module_diagnostics(&result);
    assert!(rendered.contains("error[M003]"), "{rendered}");
    assert!(rendered.contains("cycb.wings"), "{rendered}");
}

#[test]
fn check_file_accepts_clean_multi_file_programs_and_renders_no_diagnostics() {
    let dir = TempDir::new();
    let types_path = dir.0.join("types.wings");
    let main_path = dir.0.join("main.wings");
    fs::write(&types_path, "pub struct Job { id: int }\n").unwrap();
    fs::write(
        &main_path,
        "import \"./types\" { Job }\nactor M { on run(job: Job) -> int { job.id } }\n",
    )
    .unwrap();
    let result = wings_compiler::check_file(&main_path);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    assert!(result.sources.contains_key(&result.entry));
    assert!(result.analysis.is_some());
    assert!(wings_compiler::render_module_diagnostics(&result).is_empty());
}

#[test]
fn check_file_reports_unreadable_and_missing_entries_without_analysis() {
    let dir = TempDir::new();
    let missing = dir.0.join("no-such-file.wings");
    let result = wings_compiler::check_file(&missing);
    assert!(!result.sources.contains_key(&result.entry));
    assert!(result.analysis.is_none() || !result.diagnostics.is_empty());
}

#[test]
fn unreferenced_library_exports_are_checked_for_syntax_types_m012_and_capabilities() {
    let dir = TempDir::new();
    dir.success(".", &["init", "net", "--lib"]);
    let manifest_path = dir.0.join("net/wings.json");
    let mut manifest = Manifest::read(&manifest_path).unwrap();
    manifest
        .exports
        .insert("protocol".into(), "src/protocol.wings".into());
    fs::write(&manifest_path, manifest.encode().unwrap()).unwrap();
    fs::write(
        dir.0.join("net/src/lib.wings"),
        "pub fn ping() -> int => 1\n",
    )
    .unwrap();

    // 1. Syntax error in an export not imported by lib.wings must fail package check.
    fs::write(
        dir.0.join("net/src/protocol.wings"),
        "pub fn broken( -> int => 1\n",
    )
    .unwrap();
    let syntax_fail = dir.cli("net", &["check"]);
    assert!(!syntax_fail.status.success());
    assert!(
        String::from_utf8_lossy(&syntax_fail.stderr).contains("protocol.wings"),
        "{}",
        String::from_utf8_lossy(&syntax_fail.stderr)
    );

    // 2. Type error in an unreferenced export must fail package check.
    fs::write(
        dir.0.join("net/src/protocol.wings"),
        "pub fn bad_type() -> int => \"oops\"\n",
    )
    .unwrap();
    let type_fail = dir.cli("net", &["check"]);
    assert!(!type_fail.status.success());
    assert!(
        String::from_utf8_lossy(&type_fail.stderr).contains("protocol.wings"),
        "{}",
        String::from_utf8_lossy(&type_fail.stderr)
    );

    // 3. M012 public API leakage in an unreferenced export must fail package check.
    fs::write(
        dir.0.join("net/src/internal.wings"),
        "pub struct Secret { id: int }\n",
    )
    .unwrap();
    fs::write(
        dir.0.join("net/src/protocol.wings"),
        "import \"./internal\" { Secret }\npub fn expose(s: Secret) -> int => s.id\n",
    )
    .unwrap();
    let m012_fail = wings_compiler::check_file(&dir.0.join("net"));
    assert!(
        m012_fail
            .diagnostics
            .iter()
            .any(|entry| entry.diagnostic.code == "M012"),
        "{:?}",
        m012_fail.diagnostics
    );

    // 4. Valid unreferenced export passes check and contributes to check --capabilities.
    fs::write(
        dir.0.join("net/src/protocol.wings"),
        "pub import \"./internal\" { Secret }\npub fn expose(s: Secret) -> int => s.id\npub actor ExportClient { on now -> bytes => hostcall(\"clock.now_ms\", b\"\", 1s) }\n",
    )
    .unwrap();
    let caps = dir.cli("net", &["check", "--capabilities"]);
    assert!(
        caps.status.success(),
        "{}",
        String::from_utf8_lossy(&caps.stderr)
    );
    assert!(
        String::from_utf8_lossy(&caps.stdout).contains("ExportClient requires sync clock.now_ms"),
        "{}",
        String::from_utf8_lossy(&caps.stdout)
    );
}

#[test]
fn check_capabilities_excludes_nested_vendored_and_sibling_dependencies() {
    let dir = TempDir::new();
    dir.success(".", &["init", "app"]);
    dir.success(".", &["init", "sibling", "--lib"]);
    dir.success("app", &["init", "nested", "--lib"]);

    // Sibling path dependency (outside app root) with an unused actor requiring clock.now_ms.
    fs::write(
        dir.0.join("sibling/src/lib.wings"),
        "pub fn sibling_val() -> int => 1\npub actor SiblingActor { on read -> bytes => hostcall(\"clock.now_ms\", b\"\", 1s) }\n",
    )
    .unwrap();
    // Nested path dependency (inside app root) with an unused actor requiring log.json.
    fs::write(
        dir.0.join("app/nested/src/lib.wings"),
        "pub fn nested_val() -> int => 2\npub actor NestedActor { on read -> bytes => hostcall(\"log.json\", b\"\", 1s) }\n",
    )
    .unwrap();

    // Vendored remote dependency under app/vendor/sha256/ with an unused actor requiring io.tcp.
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let vendored_manifest = Manifest::new("vendored".into(), wings_sema::project::PackageKind::Lib)
        .encode()
        .unwrap();
    let vendored_src = b"pub fn vendored_val() -> int => 3\npub actor VendoredActor { state p: req? = null on run { p = hostcall_async(\"io.tcp\", b\"\", 1s, then: done) } on reply done(id: req, res: Reply<bytes>) {} }\n";
    for (name, content) in [
        ("vendored/wings.json", vendored_manifest.as_slice()),
        ("vendored/src/lib.wings", vendored_src.as_slice()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        tar.append_data(&mut header, name, content).unwrap();
    }
    let archive_bytes = tar.into_inner().unwrap().finish().unwrap();
    let hash = wings_sema::project::archive::hash(&archive_bytes);
    let digest = wings_sema::project::archive::digest(&hash).unwrap();
    let vendor_dir = dir.0.join("app/vendor/sha256");
    fs::create_dir_all(&vendor_dir).unwrap();
    fs::write(vendor_dir.join(format!("{digest}.tar.gz")), &archive_bytes).unwrap();

    let app_manifest_path = dir.0.join("app/wings.json");
    let mut app_manifest = Manifest::read(&app_manifest_path).unwrap();
    app_manifest.rpc = None;
    app_manifest.dependencies.insert(
        "sibling".into(),
        wings_sema::project::Dependency::Local {
            path: "../sibling".into(),
        },
    );
    app_manifest.dependencies.insert(
        "nested".into(),
        wings_sema::project::Dependency::Local {
            path: "nested".into(),
        },
    );
    app_manifest.dependencies.insert(
        "vendored".into(),
        wings_sema::project::Dependency::Vendored { vendor: hash },
    );
    fs::write(&app_manifest_path, app_manifest.encode().unwrap()).unwrap();

    // Root package imports pure functions from all 3 dependencies, and has no host calls itself.
    fs::write(
        dir.0.join("app/src/main.wings"),
        "import \"@sibling\" { sibling_val }\nimport \"@nested\" { nested_val }\nimport \"@vendored\" { vendored_val }\nactor Main { on total -> int => sibling_val() + nested_val() + vendored_val() }\n",
    )
    .unwrap();
    let caps = dir.cli("app", &["check", "--capabilities"]);
    let stdout = String::from_utf8_lossy(&caps.stdout);
    let stderr = String::from_utf8_lossy(&caps.stderr);
    assert!(caps.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    assert!(stdout.contains("no host capabilities"), "{stdout}");
    assert!(!stdout.contains("SiblingActor"), "{stdout}");
    assert!(!stdout.contains("NestedActor"), "{stdout}");
    assert!(!stdout.contains("VendoredActor"), "{stdout}");

    // When root package adds its own source file with a host call, only the root actor is listed.
    fs::write(
        dir.0.join("app/src/helper.wings"),
        "pub actor RootHelper { on now -> bytes => hostcall(\"clock.monotonic_ms\", b\"\", 1s) }\n",
    )
    .unwrap();
    fs::write(
        dir.0.join("app/src/main.wings"),
        "import \"@sibling\" { sibling_val }\nimport \"@nested\" { nested_val }\nimport \"@vendored\" { vendored_val }\nimport \"./helper\" { RootHelper }\nactor Main { on total -> int { let _ = spawn RootHelper()\n sibling_val() + nested_val() + vendored_val() } }\n",
    )
    .unwrap();
    let caps = dir.cli("app", &["check", "--capabilities"]);
    let stdout = String::from_utf8_lossy(&caps.stdout);
    let stderr = String::from_utf8_lossy(&caps.stderr);
    assert!(caps.status.success(), "stdout: {stdout}\nstderr: {stderr}");
    assert!(
        stdout.contains("RootHelper requires sync clock.monotonic_ms"),
        "{stdout}"
    );
    assert!(!stdout.contains("NestedActor"), "{stdout}");
    assert!(!stdout.contains("VendoredActor"), "{stdout}");
}
