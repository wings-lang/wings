use super::*;

#[test]
fn concurrent_writers_publish_once_and_recheck_winner() {
    let temp = tempfile::tempdir().unwrap();
    let data = b"verified archive";
    let hash = archive::hash(data);
    let directory = temp.path();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| publish(directory, &hash, data).unwrap());
        }
    });
    assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
    assert_eq!(archive::read(directory, &hash).unwrap().unwrap(), data);
    fs::write(
        directory.join(format!("{}.tar.gz", archive::digest(&hash).unwrap())),
        b"broken",
    )
    .unwrap();
    assert!(
        publish(directory, &hash, data)
            .unwrap_err()
            .contains("mismatch")
    );
}

#[test]
fn interrupted_fetch_and_changed_manifest_preserve_original() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join(MANIFEST);
    let url =
        "https://github.com/owner/lib/archive/0123456789abcdef0123456789abcdef01234567.tar.gz";
    let manifest = Manifest::new("app".into(), wings_sema::project::PackageKind::App);
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("src/main.wings"), "actor Main { on run {} }").unwrap();
    let bytes = manifest.encode().unwrap();
    fs::write(&path, &bytes).unwrap();
    let change = Some((false, "lib", url));
    assert!(fetch(root, false, change, |_| Err("interrupted".into())).is_err());
    assert_eq!(fs::read(&path).unwrap(), bytes);
    let directory = root.join("vendor/sha256");
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let lib = Manifest::new("lib".into(), wings_sema::project::PackageKind::Lib)
        .encode()
        .unwrap();
    for (name, content) in [
        ("lib/wings.json", lib.as_slice()),
        ("lib/src/lib.wings", b"pub fn hello() {}".as_slice()),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        tar.append_data(&mut header, name, content).unwrap();
    }
    let data = tar.into_inner().unwrap().finish().unwrap();
    publish(&directory, &archive::hash(&data), &data).unwrap();
    fetch(root, false, change, |endpoint| {
        assert!(endpoint.starts_with("https://codeload.github.com/owner/lib/tar.gz/"));
        Ok(data.clone())
    })
    .unwrap();
    assert!(fetch(root, false, change, |_| panic!()).is_err());
    assert!(package::replace(root, &bytes, &bytes).is_err());
    fetch(root, false, Some((true, "lib", url)), |_| Ok(data.clone())).unwrap();
    assert!(
        Manifest::read(&path)
            .unwrap()
            .dependencies
            .contains_key("lib")
    );
}

#[test]
fn dependency_capability_scan_covers_all_sources_and_package_labels() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::write(
        root.join(MANIFEST),
        serde_json::json!({
            "name": "app",
            "kind": "app",
            "wings": env!("CARGO_PKG_VERSION"),
            "entry": "main.wings",
            "start": "Main",
            "dependencies": {"lib": {"path": "lib"}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("main.wings"), "actor Main { on run {} }").unwrap();
    let lib = root.join("lib");
    fs::create_dir_all(lib.join("src")).unwrap();
    fs::write(
        lib.join(MANIFEST),
        serde_json::json!({
            "name": "math",
            "kind": "lib",
            "wings": env!("CARGO_PKG_VERSION"),
            "entry": "src/lib.wings"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        lib.join("src/lib.wings"),
        r#"
        actor Client {
            state pending: req? = null
            native math(m, math) { fn power(float, float) -> float = pow }
            on read -> bytes => hostcall("clock.now_ms", b"", 1s)
            on fire { pending = hostcall_async("io.tcp", b"", 1s, then: done) }
            on reply done(id: req, res: Reply<bytes>) {}
            on calc { native_async(math::power(2.0, 3.0), 1s, then: done) }
        }
        "#,
    )
    .unwrap();
    fs::write(
        lib.join("src/extra.wings"),
        r#"
        actor Extra {
            state pending: req? = null
            on fire { pending = hostcall_async("io.journal", b"", 1s, then: done) }
            on reply done(id: req, res: Reply<bytes>) {}
        }
        "#,
    )
    .unwrap();
    fs::create_dir_all(lib.join("vendor")).unwrap();
    fs::write(
        lib.join("vendor/ignored.wings"),
        r#"actor Ignored { on read -> bytes => hostcall("should.not", b"", 1s) }"#,
    )
    .unwrap();
    fs::create_dir_all(lib.join("nested")).unwrap();
    fs::write(
        lib.join("nested/wings.json"),
        serde_json::json!({
            "name": "nested",
            "kind": "lib",
            "wings": env!("CARGO_PKG_VERSION"),
            "entry": "x.wings"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        lib.join("nested/x.wings"),
        r#"actor Nested { on read -> bytes => hostcall("nested.cap", b"", 1s) }"#,
    )
    .unwrap();

    let project = Project::load(&root.join(MANIFEST)).unwrap();
    let packages = project.package_capabilities().unwrap();
    let labels: Vec<_> = packages
        .iter()
        .map(|package| package.label.as_str())
        .collect();
    assert_eq!(labels, ["@lib", "app"]);
    assert!(packages[1].capabilities.is_empty());
    let capabilities = &packages[0].capabilities;
    for expected in [
        ("clock.now_ms", false),
        ("io.tcp", true),
        ("io.journal", true),
        ("native.math", true),
    ] {
        assert!(
            capabilities.contains(&(expected.0.to_string(), expected.1)),
            "missing {expected:?}: {capabilities:?}"
        );
    }
    assert!(
        !capabilities
            .iter()
            .any(|(name, _)| name.contains("should") || name.contains("nested"))
    );
}

fn package(label: &str, capabilities: &[(&str, bool)]) -> PackageCapabilities {
    PackageCapabilities {
        label: label.to_string(),
        capabilities: capabilities
            .iter()
            .map(|(name, asynchronous)| (name.to_string(), *asynchronous))
            .collect(),
    }
}

#[test]
fn capability_report_attributes_changes_to_packages_and_lists_current_requirements() {
    let previous = vec![
        package("app", &[("clock.now_ms", false)]),
        package("@lib", &[("clock.now_ms", false), ("io.journal", true)]),
        package("@old", &[("io.journal", true)]),
    ];
    let current = vec![
        package("app", &[("clock.now_ms", false)]),
        package("@lib", &[("clock.now_ms", false), ("io.tcp", true)]),
        package("@http", &[("log.json", true)]),
    ];
    let lines = capability_report(Ok(&previous), &current);
    assert_eq!(
        lines,
        [
            "+ requires async log.json from @http",
            "+ requires async io.tcp from @lib",
            "- requires async io.journal from @lib",
            "- requires async io.journal from @old",
        ]
    );
    let lines = capability_report(
        Err("Previous graph could not be loaded: missing archive"),
        &current,
    );
    assert_eq!(
        lines[0],
        "Previous graph could not be loaded: missing archive; cannot compare capabilities; current requirements:"
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "  requires sync clock.now_ms from app")
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "  requires async io.tcp from @lib")
    );
    assert_eq!(
        capability_report(
            Err("Previous capabilities could not be scanned: bad.wings: syntax error"),
            &[package("app", &[])]
        ),
        [
            "Previous capabilities could not be scanned: bad.wings: syntax error; cannot compare capabilities; current requirements:",
            "  none"
        ]
    );
}

#[test]
fn remote_archive_scan_skips_nested_packages_and_vendor_and_flags_dynamic_capabilities() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let lib_manifest = Manifest::new("remote_lib".into(), wings_sema::project::PackageKind::Lib)
        .encode()
        .unwrap();
    let nested_manifest = Manifest::new("nested".into(), wings_sema::project::PackageKind::Lib)
        .encode()
        .unwrap();
    let main_src = br#"
        actor Client {
            state pending: req? = null
            on read(cap: str) -> bytes => hostcall(cap, b"", 1s)
            on bad -> bytes => hostcall("bad cap!", b"", 1s)
            on fire(cap: str) { pending = hostcall_async(cap, b"", 1s, then: done) }
            on reply done(id: req, res: Reply<bytes>) {}
        }
    "#;
    for (name, content) in [
        ("remote_lib/wings.json", lib_manifest.as_slice()),
        ("remote_lib/src/lib.wings", main_src.as_slice()),
        (
            "remote_lib/vendor/broken.wings",
            b"actor Broken( -> int {}".as_slice(),
        ),
        ("remote_lib/nested/wings.json", nested_manifest.as_slice()),
        (
            "remote_lib/nested/src/lib.wings",
            b"actor Nested { on read -> bytes => hostcall(\"nested.cap\", b\"\", 1s) }".as_slice(),
        ),
        (
            "remote_lib/target/generated.wings",
            b"actor Gen { on read -> bytes => hostcall(\"target.cap\", b\"\", 1s) }".as_slice(),
        ),
    ] {
        let mut header = tar::Header::new_gnu();
        header.set_size(content.len() as u64);
        tar.append_data(&mut header, name, content).unwrap();
    }
    let data = tar.into_inner().unwrap().finish().unwrap();
    let hash = archive::hash(&data);
    publish(&root.join("vendor/sha256"), &hash, &data).unwrap();

    fs::write(
        root.join(MANIFEST),
        serde_json::json!({
            "name": "app",
            "kind": "app",
            "wings": env!("CARGO_PKG_VERSION"),
            "entry": "main.wings",
            "start": "Main",
            "dependencies": {"remote": {"vendor": hash}}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(root.join("main.wings"), "actor Main { on run {} }").unwrap();

    let project = Project::load(&root.join(MANIFEST)).unwrap();
    let packages = project.package_capabilities().unwrap();
    let remote = packages
        .iter()
        .find(|pkg| pkg.label == "@remote")
        .expect("@remote package");
    assert!(remote.capabilities.contains(&("<unknown>".into(), false)));
    assert!(remote.capabilities.contains(&("<invalid>".into(), false)));
    assert!(remote.capabilities.contains(&("<unknown>".into(), true)));
    assert!(
        !remote
            .capabilities
            .iter()
            .any(|(name, _)| name.contains("nested") || name.contains("target"))
    );
}
