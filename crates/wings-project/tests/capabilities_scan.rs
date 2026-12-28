use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use wings_project::{Dependency, MANIFEST, Manifest, PackageKind, Project, archive};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wings-project-cap-{label}-{}-{nanos}",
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

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn make_tar_gz(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, content) in entries {
        let mut header = tar::Header::new_gnu();
        match content {
            Some(bytes) => {
                header.set_entry_type(tar::EntryType::Regular);
                header.set_size(bytes.len() as u64);
                header.set_mode(0o644);
                builder.append_data(&mut header, path, *bytes).unwrap();
            }
            None => {
                header.set_entry_type(tar::EntryType::Directory);
                header.set_size(0);
                header.set_mode(0o755);
                builder
                    .append_data(&mut header, path, std::io::empty())
                    .unwrap();
            }
        }
    }
    let raw = builder.into_inner().unwrap();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw).unwrap();
    encoder.finish().unwrap()
}

#[test]
fn scans_sync_async_invalid_and_unknown_capabilities_across_ast_nodes() {
    let tmp = TempDir::new("ast-scan");
    let root = tmp.path();

    let manifest = Manifest::new("scanner".into(), PackageKind::App);
    write_file(
        &root.join(MANIFEST),
        std::str::from_utf8(&manifest.encode().unwrap()).unwrap(),
    );
    write_file(
        &root.join("src/main.wings"),
        r#"
const C: int = hostcall("sys.const", 1)

fn helper(dyn_name: str, x: int = 0) -> int {
  let a = hostcall("io.sync", x)
  let b = hostcall("BAD CAP!", x)
  let c = hostcall(dyn_name, x)
  let d = hostcall()
  var m = #{ "k": hostcall("sys.map", 1) }
  m["k"] = hostcall("sys.map_assign", 2)
  let items = [hostcall("sys.list", 1)]
  let comp = [for i in items if hostcall("sys.comp_guard", i) > 0 => hostcall("sys.comp", i)]
  if hostcall("sys.if_cond", 1) > 0 {
    let _ = f"interp {hostcall("sys.interp", 1)}"
  } else {
    let f = |v: int| -> int { hostcall("sys.closure", v) }
    let _ = f(1)
  }
  match a {
    v if hostcall("sys.match_guard", v) > 0 => hostcall("sys.match_arm", v)
    _ => b + c + d + comp.len()
  }
}

actor Main {
  state s: int = hostcall("sys.state", 0)

  on run(target: pid<Main>) -> int {
    let _ = hostcall_async("io.tcp", b"hi", 100ms, then: done(1))
    let _ = hostcall_async("BAD ASYNC", b"hi", 100ms, then: done(2))
    let k = "io.dynamic"
    let _ = hostcall_async(k, b"hi", 100ms, then: done(3))
    while hostcall("sys.while", 0) > 1 {
      break
    }
    for i in 0..hostcall("sys.for_range", 1) {
      let _ = i
    }
    s
  }

  on done(tag: int, res: bytes) -> int {
    tag
  }
}

test "in test" {
  let _ = hostcall("sys.test", 1)
}
"#,
    );
    // Excluded directories & nested package must not be scanned.
    write_file(
        &root.join("vendor/ignored.wings"),
        "fn f() -> int { hostcall(\"ignored.vendor\", 1) }\n",
    );
    write_file(
        &root.join("target/ignored.wings"),
        "fn f() -> int { hostcall(\"ignored.target\", 1) }\n",
    );
    let nested = root.join("subpkg");
    let nested_manifest = Manifest::new("subpkg".into(), PackageKind::Lib);
    write_file(
        &nested.join(MANIFEST),
        std::str::from_utf8(&nested_manifest.encode().unwrap()).unwrap(),
    );
    write_file(
        &nested.join("src/lib.wings"),
        "pub fn f() -> int { hostcall(\"ignored.nested\", 1) }\n",
    );

    let project = Project::load(&root.join(MANIFEST)).unwrap();
    let results = project.package_capabilities().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].label, "scanner");

    let expected: BTreeSet<(String, bool)> = [
        ("sys.const", false),
        ("io.sync", false),
        ("<invalid>", false),
        ("<unknown>", false),
        ("sys.map", false),
        ("sys.map_assign", false),
        ("sys.list", false),
        ("sys.comp", false),
        ("sys.comp_guard", false),
        ("sys.if_cond", false),
        ("sys.interp", false),
        ("sys.closure", false),
        ("sys.match_guard", false),
        ("sys.match_arm", false),
        ("sys.state", false),
        ("sys.while", false),
        ("sys.for_range", false),
        ("sys.test", false),
        ("io.tcp", true),
        ("<invalid>", true),
        ("<unknown>", true),
    ]
    .into_iter()
    .map(|(name, async_flag)| (name.to_string(), async_flag))
    .collect();

    assert_eq!(results[0].capabilities, expected);
}

#[test]
fn scans_archived_transitive_packages_with_alias_labels_and_filters_nested() {
    let tmp = TempDir::new("archive-cap");
    let root = tmp.path();

    let leaf_manifest = Manifest::new("leaf".into(), PackageKind::Lib)
        .encode()
        .unwrap();
    let leaf_tar = make_tar_gz(&[
        ("leaf/", None),
        ("leaf/wings.json", Some(&leaf_manifest)),
        (
            "leaf/src/lib.wings",
            Some(b"pub fn fetch() -> int { hostcall(\"io.dns\", 1) }\n"),
        ),
        (
            "leaf/vendor/ignored.wings",
            Some(b"pub fn v() -> int { hostcall(\"ignored.vendor\", 1) }\n"),
        ),
        ("leaf/nested/wings.json", Some(&leaf_manifest)),
        (
            "leaf/nested/src/lib.wings",
            Some(b"pub fn n() -> int { hostcall(\"ignored.nested\", 1) }\n"),
        ),
    ]);
    let leaf_hash = archive::hash(&leaf_tar);

    let commit = "0123456789abcdef0123456789abcdef01234567";
    let leaf_url = format!("https://github.com/org/leaf/archive/{commit}.tar.gz");

    let mut mid_manifest = Manifest::new("mid".into(), PackageKind::Lib);
    mid_manifest.dependencies.insert(
        "leaf".into(),
        Dependency::Remote {
            url: leaf_url.clone(),
            hash: leaf_hash.clone(),
        },
    );
    let mid_tar = make_tar_gz(&[
        ("mid/", None),
        ("mid/wings.json", Some(&mid_manifest.encode().unwrap())),
        (
            "mid/src/lib.wings",
            Some(b"pub fn clock() -> int { hostcall(\"sys.clock\", 0) }\n"),
        ),
    ]);
    let mid_hash = archive::hash(&mid_tar);
    let mid_url = format!("https://github.com/org/mid/archive/{commit}.tar.gz");

    let mut app_manifest = Manifest::new("root-app".into(), PackageKind::App);
    app_manifest.dependencies.insert(
        "mid".into(),
        Dependency::Remote {
            url: mid_url.clone(),
            hash: mid_hash.clone(),
        },
    );
    write_file(
        &root.join(MANIFEST),
        std::str::from_utf8(&app_manifest.encode().unwrap()).unwrap(),
    );
    write_file(
        &root.join("src/main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    );

    let mid_arc: Arc<[u8]> = mid_tar.into();
    let leaf_arc: Arc<[u8]> = leaf_tar.into();
    let project = Project::resolve_with(&root.join(MANIFEST), app_manifest, false, &mut |_, h| {
        if h == mid_hash {
            Ok(mid_arc.clone())
        } else if h == leaf_hash {
            Ok(leaf_arc.clone())
        } else {
            Err(format!("unexpected hash {h}"))
        }
    })
    .unwrap();

    let caps = project.package_capabilities().unwrap();
    let labels: Vec<&str> = caps.iter().map(|c| c.label.as_str()).collect();
    assert_eq!(labels, vec!["@mid", "@mid/@leaf", "root-app"]);
    assert_eq!(
        caps[0].capabilities,
        BTreeSet::from([("sys.clock".to_string(), false)])
    );
    assert_eq!(
        caps[1].capabilities,
        BTreeSet::from([("io.dns".to_string(), false)])
    );
    assert!(caps[2].capabilities.is_empty());
}

#[test]
fn capability_scan_reports_parse_error() {
    let tmp = TempDir::new("cap-parse-err");
    let root = tmp.path();
    let manifest = Manifest::new("broken".into(), PackageKind::Lib);
    write_file(
        &root.join(MANIFEST),
        std::str::from_utf8(&manifest.encode().unwrap()).unwrap(),
    );
    write_file(&root.join("src/lib.wings"), "fn broken( { }\n");

    let project = Project::load(&root.join(MANIFEST)).unwrap();
    let err = project.package_capabilities().unwrap_err();
    assert!(err.contains("cannot scan capabilities"), "got: {err}");
}
