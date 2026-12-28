use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::Compression;
use flate2::write::GzEncoder;
use wings_project::{
    Dependency, MANIFEST, Manifest, PackageKind, Project, ProjectView, Target, analyze_file,
    analyze_input, analyze_tests, archive, public_api,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "wings-project-graph-{label}-{}-{nanos}",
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
fn diamond_dependency_graph_project_view_and_resolution() {
    let tmp = TempDir::new("diamond");
    let root = tmp.path();

    // Shared leaf library `core` with an extra export.
    let core_dir = root.join("core");
    let mut core_manifest = Manifest::new("core".into(), PackageKind::Lib);
    core_manifest
        .exports
        .insert("math".into(), PathBuf::from("src/math.wings"));
    write_file(
        &core_dir.join(MANIFEST),
        std::str::from_utf8(&core_manifest.encode().unwrap()).unwrap(),
    );
    write_file(
        &core_dir.join("src/lib.wings"),
        "pub fn base() -> int { 10 }\n",
    );
    write_file(
        &core_dir.join("src/math.wings"),
        "pub fn double(x: int) -> int { x * 2 }\n",
    );

    // Two intermediate libraries `left` and `right`, both depending on `core`.
    for name in ["left", "right"] {
        let dir = root.join(name);
        let mut m = Manifest::new(name.into(), PackageKind::Lib);
        m.dependencies.insert(
            "core".into(),
            Dependency::Local {
                path: PathBuf::from("../core"),
            },
        );
        write_file(
            &dir.join(MANIFEST),
            std::str::from_utf8(&m.encode().unwrap()).unwrap(),
        );
        write_file(
            &dir.join("src/lib.wings"),
            "import \"@core\"\nimport \"@core/math\"\npub fn value() -> int { double(base()) }\n",
        );
    }

    // Root app depending on both `left` and `right`.
    let app_dir = root.join("app");
    let mut app_manifest = Manifest::new("app".into(), PackageKind::App);
    app_manifest.http_route = Some("lookup:Main:get".into());
    app_manifest.rpc = Some(vec!["ping".into()]);
    app_manifest.dependencies.insert(
        "left".into(),
        Dependency::Local {
            path: PathBuf::from("../left"),
        },
    );
    app_manifest.dependencies.insert(
        "right".into(),
        Dependency::Local {
            path: PathBuf::from("../right"),
        },
    );
    write_file(
        &app_dir.join(MANIFEST),
        std::str::from_utf8(&app_manifest.encode().unwrap()).unwrap(),
    );
    write_file(
        &app_dir.join("src/main.wings"),
        "import \"@left\"\nimport \"@right\"\nimport \"./helper.wings\"\nactor Main {\n  on ping() -> int { value() + helper_val() }\n}\n",
    );
    write_file(
        &app_dir.join("src/helper.wings"),
        "pub fn helper_val() -> int { 1 }\n",
    );

    let (entry, project) = Project::input(&app_dir, false).unwrap();
    assert_eq!(project.entry(), Some(entry.as_path()));
    assert_eq!(project.target(), Some(&Target::App("Main".into())));
    assert_eq!(project.http_route(), Some("lookup:Main:get"));
    assert_eq!(project.rpc(), Some(&["ping".to_string()][..]));
    assert!(project.root_exports(&entry).is_empty());

    // Library entries include dependencies and their exports, excluding the app entry.
    let lib_entries = project.library_entries();
    assert!(!lib_entries.contains(&entry.as_path()));
    assert_eq!(lib_entries.len(), 4); // left/lib, right/lib, core/lib, core/math

    // Resolve alias, alias export, and relative import.
    let left_entry = project.resolve(&entry, "@left").unwrap();
    assert!(left_entry.ends_with("left/src/lib.wings"));
    let core_math = project.resolve(&left_entry, "@core/math").unwrap();
    assert!(core_math.ends_with("core/src/math.wings"));
    let helper = project.resolve(&entry, "./helper.wings").unwrap();
    assert!(helper.ends_with("app/src/helper.wings"));

    // Package keys map every root deterministically.
    let keys = project.package_keys();
    assert_eq!(keys.len(), 4);
    assert_eq!(
        keys[project.owner_root(&entry).unwrap()],
        Vec::<&str>::new()
    );
    assert_eq!(keys[project.owner_root(&left_entry).unwrap()], vec!["left"]);

    // Unknown dependency or export errors.
    assert!(
        project
            .resolve(&entry, "@missing")
            .unwrap_err()
            .contains("unknown local dependency")
    );
    assert!(
        project
            .resolve(&left_entry, "@core/missing")
            .unwrap_err()
            .contains("unknown library entry")
    );
    assert!(
        project
            .resolve(&entry, "/abs/file.wings")
            .unwrap_err()
            .contains("package imports must be relative")
    );
    assert!(
        project
            .resolve(&entry, "../../outside.wings")
            .unwrap_err()
            .contains("source outside package")
    );
    assert!(
        project
            .resolve(&entry, "../vendor/foo.wings")
            .unwrap_err()
            .contains("expected a package .wings source")
    );

    // Discover from a nested file inside `app/src/`.
    let discovered = Project::discover(&app_dir.join("src/helper.wings")).unwrap();
    assert_eq!(discovered.entry, project.entry);

    // Loading a library root exposes root_exports.
    let (_, core_proj) = Project::input(&core_dir.join(MANIFEST), false).unwrap();
    assert_eq!(core_proj.target(), Some(&Target::Lib));
    let exports = core_proj.root_exports(core_proj.entry.as_deref().unwrap());
    assert_eq!(exports.len(), 1);
    assert_eq!(exports[0].0, "math");
}

#[test]
fn graph_rejects_cycles_app_deps_frozen_local_and_boundary_crossings() {
    let tmp = TempDir::new("errors");
    let root = tmp.path();

    // 1. Cyclic dependency A -> B -> A.
    let a = root.join("cyc_a");
    let b = root.join("cyc_b");
    let mut ma = Manifest::new("a".into(), PackageKind::Lib);
    ma.dependencies.insert(
        "b".into(),
        Dependency::Local {
            path: "../cyc_b".into(),
        },
    );
    let mut mb = Manifest::new("b".into(), PackageKind::Lib);
    mb.dependencies.insert(
        "a".into(),
        Dependency::Local {
            path: "../cyc_a".into(),
        },
    );
    write_file(
        &a.join(MANIFEST),
        std::str::from_utf8(&ma.encode().unwrap()).unwrap(),
    );
    write_file(
        &b.join(MANIFEST),
        std::str::from_utf8(&mb.encode().unwrap()).unwrap(),
    );
    write_file(&a.join("src/lib.wings"), "pub fn a() -> int { 1 }\n");
    write_file(&b.join("src/lib.wings"), "pub fn b() -> int { 2 }\n");
    assert!(
        Project::load(&a.join(MANIFEST))
            .unwrap_err()
            .contains("cyclic package dependency")
    );

    // 2. App used as dependency is rejected.
    let consumer = root.join("consumer");
    let dep_app = root.join("dep_app");
    let mut mc = Manifest::new("consumer".into(), PackageKind::App);
    mc.dependencies.insert(
        "sub".into(),
        Dependency::Local {
            path: "../dep_app".into(),
        },
    );
    let md = Manifest::new("dep_app".into(), PackageKind::App);
    write_file(
        &consumer.join(MANIFEST),
        std::str::from_utf8(&mc.encode().unwrap()).unwrap(),
    );
    write_file(
        &dep_app.join(MANIFEST),
        std::str::from_utf8(&md.encode().unwrap()).unwrap(),
    );
    write_file(
        &consumer.join("src/main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    );
    write_file(
        &dep_app.join("src/main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    );
    assert!(
        Project::load(&consumer.join(MANIFEST))
            .unwrap_err()
            .contains("dependencies must be libraries")
    );

    // 3. Frozen mode rejects local path dependencies.
    let frozen_app = root.join("frozen_app");
    let local_lib = root.join("local_lib");
    let mut mf = Manifest::new("frozen_app".into(), PackageKind::App);
    mf.dependencies.insert(
        "lib".into(),
        Dependency::Local {
            path: "../local_lib".into(),
        },
    );
    let ml = Manifest::new("local_lib".into(), PackageKind::Lib);
    write_file(
        &frozen_app.join(MANIFEST),
        std::str::from_utf8(&mf.encode().unwrap()).unwrap(),
    );
    write_file(
        &local_lib.join(MANIFEST),
        std::str::from_utf8(&ml.encode().unwrap()).unwrap(),
    );
    write_file(
        &frozen_app.join("src/main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    );
    write_file(
        &local_lib.join("src/lib.wings"),
        "pub fn f() -> int { 1 }\n",
    );
    assert!(
        Project::input(&frozen_app, true)
            .unwrap_err()
            .contains("path dependencies forbidden in remote or frozen packages")
    );

    // 4. Nested sub-package boundary cannot be crossed by relative import.
    let outer = root.join("outer");
    let inner = outer.join("nested");
    let mo = Manifest::new("outer".into(), PackageKind::App);
    let mi = Manifest::new("inner".into(), PackageKind::Lib);
    write_file(
        &outer.join(MANIFEST),
        std::str::from_utf8(&mo.encode().unwrap()).unwrap(),
    );
    write_file(
        &inner.join(MANIFEST),
        std::str::from_utf8(&mi.encode().unwrap()).unwrap(),
    );
    write_file(
        &outer.join("src/main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    );
    write_file(
        &inner.join("src/lib.wings"),
        "pub fn hidden() -> int { 1 }\n",
    );
    let (outer_entry, outer_proj) = Project::input(&outer, false).unwrap();
    assert!(
        outer_proj
            .resolve(&outer_entry, "../nested/src/lib.wings")
            .unwrap_err()
            .contains("crosses a package boundary")
    );

    // 5. Missing package entry file fails load.
    let broken = root.join("broken");
    let mb = Manifest::new("broken".into(), PackageKind::App);
    write_file(
        &broken.join(MANIFEST),
        std::str::from_utf8(&mb.encode().unwrap()).unwrap(),
    );
    assert!(
        Project::load(&broken.join(MANIFEST))
            .unwrap_err()
            .contains("missing package entry")
    );

    // 6. Vendored dependency in non-root manifest is rejected.
    let top = root.join("top_v");
    let mid = root.join("mid_v");
    let mut mtop = Manifest::new("top_v".into(), PackageKind::App);
    mtop.dependencies.insert(
        "mid".into(),
        Dependency::Local {
            path: "../mid_v".into(),
        },
    );
    let mut mmid = Manifest::new("mid_v".into(), PackageKind::Lib);
    mmid.dependencies.insert(
        "vend".into(),
        Dependency::Vendored {
            vendor: format!("sha256:{}", "b".repeat(64)),
        },
    );
    write_file(
        &top.join(MANIFEST),
        std::str::from_utf8(&mtop.encode().unwrap()).unwrap(),
    );
    write_file(
        &mid.join(MANIFEST),
        std::str::from_utf8(&mmid.encode().unwrap()).unwrap(),
    );
    write_file(
        &top.join("src/main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    );
    write_file(&mid.join("src/lib.wings"), "pub fn f() -> int { 1 }\n");
    assert!(
        Project::load(&top.join(MANIFEST))
            .unwrap_err()
            .contains("vendor pins require a root manifest")
    );
}

#[test]
fn vendored_root_dependency_loads_and_reuses_archive() {
    let tmp = TempDir::new("vendored");
    let root = tmp.path();

    let lib_manifest = Manifest::new("vlib".into(), PackageKind::Lib)
        .encode()
        .unwrap();
    let tar_gz = make_tar_gz(&[
        ("vlib/", None),
        ("vlib/wings.json", Some(&lib_manifest)),
        ("vlib/src/", None),
        ("vlib/src/lib.wings", Some(b"pub fn v() -> int { 7 }\n")),
    ]);
    let hash = archive::hash(&tar_gz);
    let hex = archive::digest(&hash).unwrap();

    let mut app = Manifest::new("app".into(), PackageKind::App);
    app.dependencies.insert(
        "v1".into(),
        Dependency::Vendored {
            vendor: hash.clone(),
        },
    );
    app.dependencies.insert(
        "v2".into(),
        Dependency::Vendored {
            vendor: hash.clone(),
        },
    );
    write_file(
        &root.join(MANIFEST),
        std::str::from_utf8(&app.encode().unwrap()).unwrap(),
    );
    write_file(
        &root.join("src/main.wings"),
        "actor Main { on ping() -> int { 1 } }\n",
    );
    let vendor_file = root.join("vendor/sha256").join(format!("{hex}.tar.gz"));
    fs::create_dir_all(vendor_file.parent().unwrap()).unwrap();
    fs::write(&vendor_file, &tar_gz).unwrap();

    let project = Project::load(&root.join(MANIFEST)).unwrap();
    let e = project.entry.as_deref().unwrap();
    let p1 = project.resolve(e, "@v1").unwrap();
    let p2 = project.resolve(e, "@v2").unwrap();
    assert_eq!(p1, p2);
    assert!(project.is_remote(&p1));

    // Also verify depth > 32 limit via resolve_with chain.
    let deep = TempDir::new("deep");
    let mut chain = Vec::new();
    for i in 0..34 {
        let dir = deep.path().join(format!("p{i}"));
        let mut m = Manifest::new(
            format!("p{i}"),
            if i == 0 {
                PackageKind::App
            } else {
                PackageKind::Lib
            },
        );
        if i < 33 {
            m.dependencies.insert(
                "next".into(),
                Dependency::Local {
                    path: PathBuf::from(format!("../p{}", i + 1)),
                },
            );
        }
        write_file(
            &dir.join(MANIFEST),
            std::str::from_utf8(&m.encode().unwrap()).unwrap(),
        );
        let entry_rel = if i == 0 {
            "src/main.wings"
        } else {
            "src/lib.wings"
        };
        write_file(&dir.join(entry_rel), "pub fn ok() -> int { 1 }\n");
        chain.push(dir);
    }
    let m0 = Manifest::read(&chain[0].join(MANIFEST)).unwrap();
    let err = Project::resolve_with(&chain[0].join(MANIFEST), m0, false, &mut |_, _| {
        Ok(Arc::from([]))
    })
    .unwrap_err();
    assert!(err.contains("32"), "expected depth limit error, got: {err}");
}

#[test]
fn standalone_inputs_local_inputs_and_analysis_entrypoints() {
    let tmp = TempDir::new("standalone");
    let root = tmp.path();

    // Standalone file without wings.json.
    let solo = root.join("solo.wings");
    write_file(
        &solo,
        "pub fn add(a: int, b: int) -> int { a + b }\ntest \"adds\" {\n  add(2, 3) == 5\n}\n",
    );
    let (entry, proj) = Project::input(&solo, false).unwrap();
    assert_eq!(entry, solo);
    assert_eq!(proj.entry, None);
    assert!(
        Project::input(&solo, true)
            .unwrap_err()
            .contains("--frozen requires a package")
    );

    let local = Project::local_inputs(&solo, false).unwrap();
    assert_eq!(local.len(), 1);
    assert_eq!(local[0].0, solo);

    // Non-.wings file rejected by local_inputs.
    let txt = root.join("notes.txt");
    write_file(&txt, "hello");
    assert!(
        Project::local_inputs(&txt, false)
            .unwrap_err()
            .contains("expected a local .wings source")
    );

    // Package local_inputs puts entry first and ignores vendor/target/.git/nested package.
    let pkg = root.join("pkg");
    let m = Manifest::new("pkg".into(), PackageKind::Lib);
    write_file(
        &pkg.join(MANIFEST),
        std::str::from_utf8(&m.encode().unwrap()).unwrap(),
    );
    write_file(&pkg.join("src/a_first.wings"), "pub fn a() -> int { 1 }\n");
    write_file(
        &pkg.join("src/lib.wings"),
        "pub fn entry_fn() -> int { 2 }\n",
    );
    write_file(&pkg.join("vendor/v.wings"), "pub fn v() -> int { 3 }\n");
    write_file(&pkg.join("target/t.wings"), "pub fn t() -> int { 4 }\n");
    write_file(&pkg.join(".git/g.wings"), "pub fn g() -> int { 5 }\n");
    let sub = pkg.join("sub");
    let ms = Manifest::new("sub".into(), PackageKind::Lib);
    write_file(
        &sub.join(MANIFEST),
        std::str::from_utf8(&ms.encode().unwrap()).unwrap(),
    );
    write_file(&sub.join("src/lib.wings"), "pub fn s() -> int { 6 }\n");

    let sources = Project::local_inputs(&pkg, false).unwrap();
    assert_eq!(sources.len(), 2);
    assert!(sources[0].0.ends_with("src/lib.wings"));
    assert!(sources[1].0.ends_with("src/a_first.wings"));

    // Semantic analysis entrypoints: analyze_file, public_api, analyze_tests.
    let analyzed = analyze_file(&solo);
    assert!(
        analyzed.diagnostics.is_empty(),
        "{:?}",
        analyzed.diagnostics
    );
    assert!(analyzed.analysis.is_some());

    let (api_analysis, exports) = public_api(&pkg).unwrap();
    assert!(
        api_analysis.diagnostics.is_empty(),
        "{:?}",
        api_analysis.diagnostics
    );
    assert!(exports.iter().any(|sig| sig.contains("entry_fn")));

    let (test_analysis, tests) = analyze_tests(&solo, false, None, None).unwrap();
    assert!(
        test_analysis.diagnostics.is_empty(),
        "{:?}",
        test_analysis.diagnostics
    );
    assert_eq!(tests.len(), 1);
    assert_eq!(tests[0].name.text, "adds");

    // Failing input surfaces an M010 diagnostic instead of panicking.
    let missing_pkg = analyze_input(&solo, true);
    assert_eq!(missing_pkg.diagnostics.len(), 1);
    assert_eq!(missing_pkg.diagnostics[0].diagnostic.code, "M010");
}
