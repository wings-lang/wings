use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use wings_project::{Dependency, MANIFEST, Manifest, PackageKind, Project, archive};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "wings-project-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        Self(temp_dir(label))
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

fn valid_hash() -> String {
    format!("sha256:{}", "a".repeat(64))
}

fn valid_url() -> String {
    format!(
        "https://github.com/wings-lang/sample/archive/{}.tar.gz",
        "0123456789abcdef".repeat(2) + "01234567"
    )
}

fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(raw).unwrap();
    encoder.finish().unwrap()
}

fn build_tar_bytes(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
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
    builder.into_inner().unwrap()
}

fn build_tar_gz(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
    gzip_bytes(&build_tar_bytes(entries))
}

fn resolve_single_remote(
    root: &Path,
    tar_gz: Vec<u8>,
    expected_hash: Option<&str>,
) -> Result<Project, String> {
    let src_dir = root.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(
        src_dir.join("main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    )
    .unwrap();

    let hash = expected_hash
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| archive::hash(&tar_gz));
    let mut app = Manifest::new("app".into(), PackageKind::App);
    app.dependencies.insert(
        "dep".into(),
        Dependency::Remote {
            url: valid_url(),
            hash,
        },
    );
    let manifest_path = root.join(MANIFEST);
    fs::write(&manifest_path, app.encode().unwrap()).unwrap();

    let payload: std::sync::Arc<[u8]> = tar_gz.into();
    Project::resolve_with(&manifest_path, app, false, &mut |_url, _hash| {
        Ok(payload.clone())
    })
}

#[test]
fn manifest_new_encode_read_and_snapshot_roundtrip() {
    let tmp = TempDir::new("manifest-roundtrip");

    let app = Manifest::new("demo-app".into(), PackageKind::App);
    assert_eq!(app.kind, PackageKind::App);
    assert_eq!(app.version, None);
    assert_eq!(app.entry, PathBuf::from("src/main.wings"));
    assert_eq!(app.start.as_deref(), Some("Main"));

    let encoded = app.encode().unwrap();
    assert!(encoded.ends_with(b"\n"));
    let path = tmp.path().join(MANIFEST);
    fs::write(&path, &encoded).unwrap();

    let (parsed, raw) = Manifest::snapshot(&path).unwrap();
    assert_eq!(raw, encoded);
    assert_eq!(parsed.name, "demo-app");
    assert_eq!(parsed.start.as_deref(), Some("Main"));

    let reread = Manifest::read(&path).unwrap();
    assert_eq!(reread.entry, PathBuf::from("src/main.wings"));

    // Oversized manifest is rejected on read.
    let big = tmp.path().join("big.json");
    fs::write(&big, vec![b' '; 64 * 1024 + 1]).unwrap();
    assert!(Manifest::read(&big).unwrap_err().contains("64 KiB"));

    // Directory is rejected as non-regular manifest.
    let dir_path = tmp.path().join("not-a-file");
    fs::create_dir(&dir_path).unwrap();
    assert!(
        Manifest::read(&dir_path)
            .unwrap_err()
            .contains("regular project manifest")
    );

    #[cfg(unix)]
    {
        let link = tmp.path().join("link.json");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(
            Manifest::read(&link)
                .unwrap_err()
                .contains("regular project manifest")
        );
    }
}

#[test]
fn manifest_validation_rejects_invalid_fields() {
    let tmp = TempDir::new("manifest-invalid");
    let write_and_read = |name: &str, content: &str| {
        let p = tmp.path().join(name);
        fs::write(&p, content).unwrap();
        Manifest::read(&p)
    };

    // Wrong Wings toolchain version.
    let mut m = Manifest::new("app".into(), PackageKind::App);
    m.wings = "9.9.9".into();
    assert!(m.encode().unwrap_err().contains("requires Wings 9.9.9"));

    // Empty / whitespace / control-char package names.
    for bad_name in ["", "   ", "bad\nname", "bad\tname"] {
        let mut m = Manifest::new(bad_name.into(), PackageKind::App);
        m.wings = env!("CARGO_PKG_VERSION").into();
        assert!(m.encode().unwrap_err().contains("invalid package name"));
    }

    // Entry must be relative .wings path.
    for bad_entry in ["/abs/main.wings", "src/main.txt", "src/main"] {
        let mut m = Manifest::new("app".into(), PackageKind::App);
        m.entry = PathBuf::from(bad_entry);
        assert!(
            m.encode()
                .unwrap_err()
                .contains("entry must be a relative .wings path")
        );
    }

    // Start actor mismatches package kind.
    let mut m = Manifest::new("app".into(), PackageKind::App);
    m.start = None;
    assert!(
        m.encode()
            .unwrap_err()
            .contains("app requires a start actor")
    );
    m.start = Some(String::new());
    assert!(
        m.encode()
            .unwrap_err()
            .contains("app requires a start actor")
    );

    let mut lib = Manifest::new("lib".into(), PackageKind::Lib);
    lib.start = Some("Main".into());
    assert!(
        lib.encode()
            .unwrap_err()
            .contains("lib cannot declare a start actor")
    );

    // http_route validation.
    let mut app = Manifest::new("app".into(), PackageKind::App);
    app.http_route = Some("lookup:Main:get,post".into());
    assert!(app.encode().is_ok());

    for bad_route in [
        "only:two",
        "a:b:c:d",
        ":Main:get",
        "lookup::get",
        "lookup:Main:get,",
    ] {
        let mut app = Manifest::new("app".into(), PackageKind::App);
        app.http_route = Some(bad_route.into());
        assert!(app.encode().unwrap_err().contains("http_route"));
    }
    let mut lib = Manifest::new("lib".into(), PackageKind::Lib);
    lib.http_route = Some("lookup:Main:get".into());
    assert!(lib.encode().unwrap_err().contains("http_route"));

    // rpc validation.
    let mut app = Manifest::new("app".into(), PackageKind::App);
    app.rpc = Some(vec!["ping".into(), "get_status".into()]);
    assert!(app.encode().is_ok());

    let mut app = Manifest::new("app".into(), PackageKind::App);
    app.rpc = Some(vec!["ping".into(), "ping".into()]);
    assert!(
        app.encode()
            .unwrap_err()
            .contains("invalid or duplicate rpc")
    );

    let mut app = Manifest::new("app".into(), PackageKind::App);
    app.rpc = Some(vec!["123bad".into()]);
    assert!(
        app.encode()
            .unwrap_err()
            .contains("invalid or duplicate rpc")
    );

    let mut lib = Manifest::new("lib".into(), PackageKind::Lib);
    lib.rpc = Some(vec!["ping".into()]);
    assert!(lib.encode().unwrap_err().contains("rpc requires an app"));

    // Library exports validation.
    let mut lib = Manifest::new("lib".into(), PackageKind::Lib);
    lib.exports
        .insert("sub-mod_1".into(), PathBuf::from("src/sub.wings"));
    assert!(lib.encode().is_ok());

    for (alias, path) in [
        ("", "src/a.wings"),
        ("bad/slash", "src/a.wings"),
        ("bad space", "src/a.wings"),
        ("ok", "/abs/a.wings"),
        ("ok", "src/a.rs"),
    ] {
        let mut lib = Manifest::new("lib".into(), PackageKind::Lib);
        lib.exports.insert(alias.into(), PathBuf::from(path));
        assert!(lib.encode().unwrap_err().contains("invalid library export"));
    }
    let mut app = Manifest::new("app".into(), PackageKind::App);
    app.exports
        .insert("sub".into(), PathBuf::from("src/sub.wings"));
    assert!(app.encode().unwrap_err().contains("invalid library export"));

    // Dependency validation.
    for (alias, dep) in [
        (
            "",
            Dependency::Local {
                path: PathBuf::from("../dep"),
            },
        ),
        (
            "bad/name",
            Dependency::Local {
                path: PathBuf::from("../dep"),
            },
        ),
        (
            "dep",
            Dependency::Local {
                path: PathBuf::from(""),
            },
        ),
        (
            "dep",
            Dependency::Local {
                path: PathBuf::from("/abs/dep"),
            },
        ),
        (
            "dep",
            Dependency::Vendored {
                vendor: "not-a-hash".into(),
            },
        ),
        (
            "dep",
            Dependency::Remote {
                url: "https://example.com/a.tar.gz".into(),
                hash: valid_hash(),
            },
        ),
        (
            "dep",
            Dependency::Remote {
                url: valid_url(),
                hash: "sha256:UPPERCASE".into(),
            },
        ),
    ] {
        let mut app = Manifest::new("app".into(), PackageKind::App);
        app.dependencies.insert(alias.into(), dep);
        assert!(
            app.encode().is_err(),
            "expected invalid dependency {alias:?}"
        );
    }

    // Duplicate dependency alias in raw JSON is rejected.
    let dup_json = format!(
        r#"{{
            "name": "app",
            "kind": "app",
            "wings": "{}",
            "entry": "src/main.wings",
            "start": "Main",
            "dependencies": {{
                "util": {{"path": "../a"}},
                "util": {{"path": "../b"}}
            }}
        }}"#,
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        write_and_read("dup.json", &dup_json)
            .unwrap_err()
            .contains("duplicate dependency alias")
    );

    // Unknown top-level field rejected by deny_unknown_fields.
    let unknown_json = format!(
        r#"{{
            "name": "app",
            "kind": "app",
            "wings": "{}",
            "entry": "src/main.wings",
            "start": "Main",
            "extra": true
        }}"#,
        env!("CARGO_PKG_VERSION")
    );
    assert!(write_and_read("unknown.json", &unknown_json).is_err());
}

#[test]
fn archive_endpoint_hash_digest_and_read_cache_checks() {
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let url = format!("https://github.com/my-org.1/my_repo-2/archive/{commit}.tar.gz");
    assert_eq!(
        archive::endpoint(&url).unwrap(),
        format!("https://codeload.github.com/my-org.1/my_repo-2/tar.gz/{commit}")
    );

    for bad in [
        "http://github.com/a/b/archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
        "https://gitlab.com/a/b/archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
        "https://github.com/a/b/archive/0123456789abcdef0123456789abcdef01234567.zip",
        "https://github.com/./b/archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
        "https://github.com/../b/archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
        "https://github.com/a/../archive/0123456789abcdef0123456789abcdef01234567.tar.gz",
        "https://github.com/a/b/releases/0123456789abcdef0123456789abcdef01234567.tar.gz",
        "https://github.com/a/b/archive/0123456789abcdef.tar.gz",
        "https://github.com/a/b/archive/zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz.tar.gz",
        "https://github.com/a/b/archive/0123456789abcdef0123456789abcdef01234567/extra.tar.gz",
        &format!(
            "https://github.com/{}/repo/archive/{commit}.tar.gz",
            "a".repeat(101)
        ),
    ] {
        assert!(
            archive::endpoint(bad).is_err(),
            "expected invalid URL: {bad}"
        );
    }

    let h = archive::hash(b"hello wings");
    assert_eq!(h.len(), 7 + 64);
    assert_eq!(archive::digest(&h).unwrap().len(), 64);

    for bad_hash in [
        "",
        "md5:0123",
        &format!("sha256:{}", "A".repeat(64)),
        &format!("sha256:{}", "a".repeat(63)),
        &format!("sha256:{}", "a".repeat(65)),
        &format!("sha256:{}g", "a".repeat(63)),
    ] {
        assert!(archive::digest(bad_hash).is_err(), "bad hash: {bad_hash}");
    }

    // archive::read and archive::cached tests.
    let tmp = TempDir::new("archive-read");
    let data = b"sample archive payload";
    let digest_str = archive::hash(data);
    let hex = archive::digest(&digest_str).unwrap();

    // Missing file returns Ok(None).
    assert_eq!(archive::read(tmp.path(), &digest_str).unwrap(), None);

    // Valid vendored archive is read and verified.
    let vendor_dir = tmp.path().join("vendor/sha256");
    fs::create_dir_all(&vendor_dir).unwrap();
    let file_path = vendor_dir.join(format!("{hex}.tar.gz"));
    fs::write(&file_path, data).unwrap();
    assert_eq!(
        archive::read(&vendor_dir, &digest_str).unwrap().as_deref(),
        Some(data.as_slice())
    );
    assert_eq!(
        archive::cached(tmp.path(), &digest_str, true)
            .unwrap()
            .as_deref(),
        Some(data.as_slice())
    );

    // Corrupted contents fail digest verification.
    fs::write(&file_path, b"corrupted").unwrap();
    assert!(
        archive::read(&vendor_dir, &digest_str)
            .unwrap_err()
            .contains("digest mismatch")
    );

    // Non-regular entry (directory) at archive path is rejected.
    fs::remove_file(&file_path).unwrap();
    fs::create_dir(&file_path).unwrap();
    assert!(
        archive::read(&vendor_dir, &digest_str)
            .unwrap_err()
            .contains("expected regular archive")
    );

    // Frozen cache miss returns None without touching global cache.
    let missing_hash = archive::hash(b"never-stored-anywhere-123456");
    assert_eq!(
        archive::cached(tmp.path(), &missing_hash, true).unwrap(),
        None
    );

    // Non-directory `vendor` path is rejected.
    let bad_vendor = TempDir::new("bad-vendor");
    fs::write(bad_vendor.path().join("vendor"), b"file").unwrap();
    assert!(
        archive::cached(bad_vendor.path(), &missing_hash, true)
            .unwrap_err()
            .contains("expected regular directory")
    );
}

#[test]
fn archive_unpack_accepts_valid_package_and_ignores_non_wings_files() {
    let tmp = TempDir::new("archive-valid");
    let lib_manifest = Manifest::new("dep".into(), PackageKind::Lib)
        .encode()
        .unwrap();
    let tar_gz = build_tar_gz(&[
        ("dep-1234/", None),
        ("dep-1234/wings.json", Some(&lib_manifest)),
        ("dep-1234/README.md", Some(b"# ignored markdown")),
        ("dep-1234/src/", None),
        (
            "dep-1234/src/lib.wings",
            Some(b"pub fn answer() -> int { 42 }\n"),
        ),
    ]);
    let expected_hash = archive::hash(&tar_gz);
    let project = resolve_single_remote(tmp.path(), tar_gz, None).unwrap();

    let hashes: Vec<&str> = project.hashes().collect();
    assert_eq!(hashes, vec![expected_hash.as_str()]);

    let dep_entry =
        wings_project::ProjectView::resolve(&project, project.entry.as_deref().unwrap(), "@dep")
            .unwrap();
    assert!(project.is_remote(&dep_entry));
    assert!(!project.is_remote(project.entry.as_deref().unwrap()));
    assert_eq!(
        project.read_source(&dep_entry).unwrap(),
        "pub fn answer() -> int { 42 }\n"
    );
    // Ignored README.md is not retained in the unpacked archive map.
    let readme = dep_entry
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("README.md");
    assert!(project.source(&readme).unwrap().is_err());
}

#[test]
fn archive_unpack_rejects_security_and_structural_violations() {
    let lib_manifest = Manifest::new("dep".into(), PackageKind::Lib)
        .encode()
        .unwrap();
    let lib_src = b"pub fn ok() -> int { 1 }\n";

    // 1. Digest mismatch.
    let tmp = TempDir::new("arch-digest");
    let tar_gz = build_tar_gz(&[
        ("dep/", None),
        ("dep/wings.json", Some(&lib_manifest)),
        ("dep/src/lib.wings", Some(lib_src)),
    ]);
    let wrong_hash = format!("sha256:{}", "0".repeat(64));
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, Some(&wrong_hash))
            .unwrap_err()
            .contains("digest mismatch")
    );

    // 2. Trailing gzip bytes after stream.
    let tmp = TempDir::new("arch-trailing-gz");
    let mut tar_gz = build_tar_gz(&[
        ("dep/", None),
        ("dep/wings.json", Some(&lib_manifest)),
        ("dep/src/lib.wings", Some(lib_src)),
    ]);
    tar_gz.extend_from_slice(b"trailing");
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, None)
            .unwrap_err()
            .contains("truncated archive or trailing gzip data")
    );

    // 3. Non-zero trailing tar data after end marker.
    let tmp = TempDir::new("arch-trailing-tar");
    let mut raw_tar = build_tar_bytes(&[
        ("dep/", None),
        ("dep/wings.json", Some(&lib_manifest)),
        ("dep/src/lib.wings", Some(lib_src)),
    ]);
    raw_tar.extend_from_slice(&[1u8; 512]);
    raw_tar.extend_from_slice(&[0u8; 1024]);
    let err = resolve_single_remote(tmp.path(), gzip_bytes(&raw_tar), None).unwrap_err();
    assert!(err.contains("tar:"), "unexpected error: {err}");

    // 4. Missing root wings.json.
    let tmp = TempDir::new("arch-no-manifest");
    let tar_gz = build_tar_gz(&[("dep/", None), ("dep/src/lib.wings", Some(lib_src))]);
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, None)
            .unwrap_err()
            .contains("missing root wings.json")
    );

    // 5. Multiple top-level directories.
    let tmp = TempDir::new("arch-multi-root");
    let tar_gz = build_tar_gz(&[
        ("dep1/", None),
        ("dep1/wings.json", Some(&lib_manifest)),
        ("dep2/", None),
    ]);
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, None)
            .unwrap_err()
            .contains("expected one top-level directory")
    );

    // 6. Case-insensitive path conflict.
    let tmp = TempDir::new("arch-case");
    let tar_gz = build_tar_gz(&[
        ("dep/", None),
        ("dep/wings.json", Some(&lib_manifest)),
        ("dep/src/", None),
        ("dep/src/Foo.wings", Some(lib_src)),
        ("dep/src/foo.wings", Some(lib_src)),
    ]);
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, None)
            .unwrap_err()
            .contains("duplicate path")
    );

    // 7. Directory case conflict (`Src/a.wings` vs `src/b.wings`).
    let tmp = TempDir::new("arch-dir-case");
    let tar_gz = build_tar_gz(&[
        ("dep/", None),
        ("dep/wings.json", Some(&lib_manifest)),
        ("dep/Src/a.wings", Some(lib_src)),
        ("dep/src/b.wings", Some(lib_src)),
    ]);
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, None)
            .unwrap_err()
            .contains("case conflict")
    );

    // 8. File used as directory (`dep/src` regular file + `dep/src/lib.wings`).
    let tmp = TempDir::new("arch-file-as-dir");
    let tar_gz = build_tar_gz(&[
        ("dep/", None),
        ("dep/wings.json", Some(&lib_manifest)),
        ("dep/src", Some(b"not a dir")),
        ("dep/src/lib.wings", Some(lib_src)),
    ]);
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, None)
            .unwrap_err()
            .contains("file used as directory")
    );

    // 9. Unsupported symlink entry inside tar.
    let tmp = TempDir::new("arch-symlink");
    let mut builder = tar::Builder::new(Vec::new());
    let mut dir_hdr = tar::Header::new_gnu();
    dir_hdr.set_entry_type(tar::EntryType::Directory);
    dir_hdr.set_size(0);
    builder
        .append_data(&mut dir_hdr, "dep/", std::io::empty())
        .unwrap();
    let mut sym_hdr = tar::Header::new_gnu();
    sym_hdr.set_entry_type(tar::EntryType::Symlink);
    sym_hdr.set_size(0);
    builder
        .append_link(&mut sym_hdr, "dep/link.wings", "/etc/passwd")
        .unwrap();
    let raw = builder.into_inner().unwrap();
    assert!(
        resolve_single_remote(tmp.path(), gzip_bytes(&raw), None)
            .unwrap_err()
            .contains("unsupported entry")
    );

    // 10. Invalid path characters (`:` / `\`).
    let tmp = TempDir::new("arch-bad-path");
    let mut builder = tar::Builder::new(Vec::new());
    let mut hdr = tar::Header::new_gnu();
    hdr.set_entry_type(tar::EntryType::Regular);
    hdr.set_size(lib_manifest.len() as u64);
    builder
        .append_data(&mut hdr, "dep/bad:name.wings", &lib_manifest[..])
        .unwrap();
    let raw = builder.into_inner().unwrap();
    assert!(
        resolve_single_remote(tmp.path(), gzip_bytes(&raw), None)
            .unwrap_err()
            .contains("invalid path")
    );

    // 11. Remote dependency containing a local path dependency is forbidden.
    let tmp = TempDir::new("arch-remote-local");
    let mut bad_lib = Manifest::new("dep".into(), PackageKind::Lib);
    bad_lib.dependencies = BTreeMap::from([(
        "local".into(),
        Dependency::Local {
            path: PathBuf::from("../other"),
        },
    )]);
    let tar_gz = build_tar_gz(&[
        ("dep/", None),
        ("dep/wings.json", Some(&bad_lib.encode().unwrap())),
        ("dep/src/lib.wings", Some(lib_src)),
    ]);
    assert!(
        resolve_single_remote(tmp.path(), tar_gz, None)
            .unwrap_err()
            .contains("path dependencies forbidden in remote or frozen packages")
    );
}
