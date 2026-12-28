use std::fs;
use std::path::Path;
use std::process::Command;

use flate2::{Compression, write::GzEncoder};
use serde_json::{Value, json};
use wings_sema::project::{Manifest, Project, archive};

const URL: &str =
    "https://github.com/example/lib/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";

fn library(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for (name, data) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, format!("release/{name}"), *data)
            .unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

fn store(directory: &Path, code: &str, deps: Value) -> Value {
    let manifest = json!({"kind":"lib","name":"lib","entry":"lib.wings","wings":env!("CARGO_PKG_VERSION"),"dependencies":deps});
    let bytes = library(&[
        ("wings.json", manifest.to_string().as_bytes()),
        ("lib.wings", code.as_bytes()),
    ]);
    let hash = archive::hash(&bytes);
    let name = format!("{}.tar.gz", archive::digest(&hash).unwrap());
    fs::create_dir_all(directory).unwrap();
    fs::write(directory.join(name), bytes).unwrap();
    json!({"url":URL,"hash":hash})
}

fn app(root: &Path, deps: Value, code: &str) {
    let manifest = json!({"kind":"app","name":"app","start":"Main","entry":"main.wings","wings":env!("CARGO_PKG_VERSION"),"dependencies":deps});
    fs::write(root.join("wings.json"), manifest.to_string()).unwrap();
    fs::write(root.join("main.wings"), code).unwrap();
}

fn cli(root: &Path, args: &[&str], success: bool) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_wings"))
        .args(args)
        .current_dir(root)
        .env("WINGS_CACHE_DIR", root.join("cache"))
        .env("PATH", root.join("empty"))
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr).into_owned();
    assert_eq!(result.status.success(), success, "{args:?}: {stderr}");
    stderr
}

#[test]
fn vendor_only_dependencies_never_fall_back_to_global_cache_or_network() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let global = root.join("cache/packages/sha256");
    let dependency = store(&global, "pub fn value() -> int => 7", json!({}));
    app(
        root,
        json!({"local":{"vendor":dependency["hash"]}}),
        "import \"@local\" { value }\nactor Main { on run -> int => value() }",
    );
    assert!(cli(root, &["check"], false).contains("missing vendored archive"));
    assert!(cli(root, &["fetch"], false).contains("missing vendored archive"));
    fs::create_dir(root.join("vendor")).unwrap();
    fs::rename(global, root.join("vendor/sha256")).unwrap();
    cli(root, &["fetch", "--vendor"], true);
    cli(root, &["check", "--frozen"], true);
}

#[test]
fn rejects_oversized_expansion_and_links_before_loading_sources() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Symlink);
    header.set_size(0);
    tar.append_link(&mut header, "archive/link", "other")
        .unwrap();
    let linked = tar.into_inner().unwrap().finish().unwrap();
    for (data, reason) in [
        (linked, "unsupported entry"),
        (
            library(&[("huge", &vec![0; 32 << 20])]),
            "expanded archive exceeds",
        ),
    ] {
        let hash = archive::hash(&data);
        app(
            root,
            json!({"lib":{"url":URL,"hash":hash}}),
            "actor Main { on run {} }",
        );
        let path = root.join("wings.json");
        let result =
            Project::resolve_with(&path, Manifest::read(&path).unwrap(), false, &mut |_, _| {
                Ok(data.clone().into())
            });
        let error = result.unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn diamond_vendors_once_and_builds_with_no_cache_or_downloads() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let cache = root.join("cache/packages/sha256");
    let base = store(&cache, "pub struct Row { value: int }", json!({}));
    let deps = json!({"base":base});
    let left = store(
        &cache,
        "pub import \"@base\" { Row } pub fn make() -> Row => Row { value: 42 }",
        deps.clone(),
    );
    let right = store(
        &cache,
        "pub import \"@base\" { Row } pub fn read(row: Row) -> int => row.value",
        deps,
    );
    let code = "import \"@left\" { make } import \"@right\" { read } actor Main { on get -> int => read(make()) }";
    app(root, json!({"left":left,"right":right}), code);
    cli(root, &["check"], true);
    assert!(cli(root, &["check", "--frozen"], false).contains("@left"));
    for _ in 0..2 {
        cli(root, &["fetch", "--vendor"], true);
    }
    let vendor = root.join("vendor/sha256");
    assert_eq!(fs::read_dir(&vendor).unwrap().count(), 3);
    let item = fs::read_dir(&vendor)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let saved = fs::read(&item).unwrap();
    fs::write(&item, b"bad").unwrap();
    assert!(cli(root, &["check"], false).contains("digest mismatch"));
    cli(root, &["fetch", "--vendor"], false);
    assert_eq!(fs::read(&item).unwrap(), b"bad");
    fs::write(&item, saved).unwrap();
    fs::remove_dir_all(&cache).unwrap();
    cli(root, &["check", "main.wings", "--frozen"], true);
    cli(root, &["build-app", ".", "--frozen", "-o", "out"], true);
    let other = store(&cache, "pub struct Row { value: int }\n", json!({}));
    let right = store(
        &cache,
        "pub import \"@base\" { Row } pub fn read(row: Row) -> int => row.value",
        json!({"base":other}),
    );
    app(root, json!({"left":left,"right":right}), code);
    assert!(cli(root, &["check"], false).contains("T005"));
}

#[test]
fn reject_invalid_archives_and_local_edges_even_when_unused() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let directory = root.join("vendor/sha256");
    let invalid = store(
        &directory,
        "pub fn clean() {}",
        json!({"local":{"path":"../local"}}),
    );
    app(root, json!({"bad":invalid}), "actor Main { on run {} }");
    assert!(cli(root, &["check"], false).contains("@local"));
    for (data, reason) in [
        (library(&[("Foo", b""), ("foo", b"")]), "duplicate path"),
        (
            library(&[("a", b""), ("a/item", b"")]),
            "file used as directory",
        ),
        (library(&[("lib.wings", b"")]), "missing root"),
        (vec![1, 2, 3], "gzip"),
    ] {
        let hash = archive::hash(&data);
        app(
            root,
            json!({"bad":{"url":URL,"hash":hash}}),
            "actor Main { on run {} }",
        );
        let path = root.join("wings.json");
        let result =
            Project::resolve_with(&path, Manifest::read(&path).unwrap(), false, &mut |_, _| {
                Ok(data.clone().into())
            });
        let error = result.unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
    app(
        root,
        json!({"bad":{"path":"../local"}}),
        "actor Main { on run {} }",
    );
    assert!(cli(root, &["check", "--frozen"], false).contains("path dependencies"));
}

#[test]
fn pins_and_capability_contracts_are_checked_before_build() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("wings.json");
    app(
        root,
        json!({}),
        "actor Main { on run -> bytes => hostcall(\"clock.now_ms\", b\"\", 100ms) }",
    );
    cli(root, &["check"], true);
    let bytes = fs::read(&path).unwrap();
    cli(root, &["build", "--frozen"], true);
    let artifact: Value =
        serde_json::from_slice(&fs::read(root.join("target/actor/manifest.json")).unwrap())
            .unwrap();
    assert_eq!(
        artifact["actors"][0]["capabilities"],
        json!([["clock.now_ms", false]])
    );
    for bad in [
        "https://github.com/org/repo/archive/main.tar.gz",
        "http://other.org",
        "https://github.com/../repo/archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
    ] {
        cli(root, &["fetch", "--add", "math", bad], false);
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
    fs::write(
        root.join("main.wings"),
        "actor Main { on run(name: str) -> bytes => hostcall(name, b\"\", 100ms) }",
    )
    .unwrap();
    assert!(cli(root, &["check"], false).contains("literal"));
}

#[test]
fn manifests_reject_the_removed_requires_field() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join("wings.json"),
        json!({
            "kind": "app",
            "name": "app",
            "start": "Main",
            "entry": "main.wings",
            "wings": env!("CARGO_PKG_VERSION"),
            "requires": ["clock.now_ms"]
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("main.wings"), "actor Main { on run {} }").unwrap();
    assert!(cli(root, &["check"], false).contains("unknown field"));
}

#[test]
fn frozen_application_imports_registry_through_the_vendored_entry() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/standard");
    let mut files = fs::read_dir(source)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (
                path.file_name().unwrap().to_str().unwrap().to_owned(),
                fs::read(path).unwrap(),
            )
        })
        .collect::<Vec<_>>();
    files.sort_by(|left, right| left.0.cmp(&right.0));
    let bytes = library(
        &files
            .iter()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice()))
            .collect::<Vec<_>>(),
    );
    let hash = archive::hash(&bytes);
    let vendor = root.join("vendor/sha256");
    fs::create_dir_all(&vendor).unwrap();
    fs::write(
        vendor.join(format!("{}.tar.gz", archive::digest(&hash).unwrap())),
        bytes,
    )
    .unwrap();
    app(
        root,
        json!({"standard":{"vendor":hash}}),
        r#"import "@standard" { Registry, new_registry, registry_len }
actor Main {
  state rooms: Registry<int, int> = new_registry::<int, int>(32)
  pub on count -> int => registry_len(rooms)
}"#,
    );
    cli(root, &["check", "--frozen"], true);
    cli(root, &["build-app", "--frozen"], true);
}
