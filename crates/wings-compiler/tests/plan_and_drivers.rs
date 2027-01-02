use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use wings_compiler::{
    Listener, check, check_file, driver_for, explain_build, linked_drivers, render_diagnostics,
    render_module_diagnostics, requirements,
};
use wings_sema::project::Target;

#[test]
fn driver_for_and_linked_drivers_cover_all_capabilities_and_listeners() {
    assert_eq!(driver_for("io.tcp", true), Some("outbound"));
    assert_eq!(driver_for("io.tcp", false), None);
    assert_eq!(driver_for("io.tcp.listen", true), Some("inbound"));
    assert_eq!(driver_for("io.store", true), Some("store"));
    assert_eq!(driver_for("clock.now_ms", false), Some("clock"));
    assert_eq!(driver_for("clock.monotonic_ms", false), Some("clock"));
    assert_eq!(driver_for("clock.now_ms", true), None);
    assert_eq!(driver_for("rand.bytes", false), Some("random"));
    assert_eq!(driver_for("rand.bytes", true), None);
    assert_eq!(driver_for("config.get", false), Some("config"));
    assert_eq!(driver_for("config.get", true), None);
    assert_eq!(driver_for("log.json", true), Some("log"));
    assert_eq!(driver_for("log.json", false), None);
    assert_eq!(driver_for("port.sqlite", true), Some("ports"));
    assert_eq!(driver_for("native.crypto", true), Some("ports"));
    assert_eq!(driver_for("port.sqlite", false), None);
    assert_eq!(driver_for("unknown.cap", true), None);

    let caps = [
        ("io.tcp", true),
        ("io.store", true),
        ("clock.now_ms", false),
        ("rand.bytes", false),
        ("config.get", false),
        ("log.json", true),
        ("port.ext", true),
        ("custom.ignored", false),
    ];
    let http_drivers = linked_drivers(caps, Some(Listener::Http));
    assert_eq!(
        http_drivers,
        BTreeSet::from([
            "clock", "config", "http", "log", "outbound", "ports", "random", "store"
        ])
    );

    let tcp_drivers = linked_drivers([("io.tcp.listen", true)], Some(Listener::Tcp));
    assert_eq!(tcp_drivers, BTreeSet::from(["inbound", "tcp"]));

    assert!(linked_drivers(std::iter::empty(), None).is_empty());
}

#[test]
fn explain_build_and_requirements_report_retained_trimmed_capabilities_and_drivers() {
    let source = r#"
actor DeadActor {
  state x = 0
  on unused() -> int {
    let _ = hostcall("clock.now_ms", b"", 1s)
    x
  }
}

actor Worker {
  state n = 0
  pub on ping() -> int {
    let _ = hostcall("clock.now_ms", b"", 1s)
    n + 1
  }
}

actor Main {
  state w: pid<Worker>? = null
  pub on run() -> int {
    let _ = hostcall_async("io.tcp", b"hi", 1s, then: done)
    if let p = w {
      let _ = p.ask(ping(), timeout: 1s, then: on_ping)
    } else {
      w = spawn Worker()
    }
    0
  }
  on reply on_ping(id: req, r: Reply<int>) {}
  on reply done(id: req, r: Reply<bytes>) {}
}
"#;
    let mut analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    analysis.target = Some(Target::App("Main".into()));
    analysis.rpc = Some(vec!["run".into()]);

    // Only live actors (Main, Worker) appear in requirements; DeadActor is trimmed.
    let reqs: BTreeSet<(&str, &str, bool)> = requirements(&analysis).collect();
    assert!(reqs.contains(&("Main", "io.tcp", true)));
    assert!(reqs.contains(&("Worker", "clock.now_ms", false)));
    assert!(!reqs.iter().any(|(actor, _, _)| *actor == "DeadActor"));

    // build-app plan omits linked drivers line.
    let app_plan = explain_build(&analysis, "build-app", None).unwrap();
    assert!(app_plan.contains("entry: Main"));
    assert!(app_plan.contains("actor Main"));
    assert!(app_plan.contains("actor Worker"));
    assert!(app_plan.contains("trimmed:\n  actor DeadActor"));
    assert!(app_plan.contains("async io.tcp"));
    assert!(app_plan.contains("sync clock.now_ms"));
    assert!(app_plan.contains("rpc: run"));
    assert!(app_plan.contains("http_route: (none)"));
    assert!(!app_plan.contains("linked drivers:"));

    // build-exe plan includes linked drivers for live capabilities + listener.
    let exe_plan = explain_build(&analysis, "build-exe", Some(Listener::Http)).unwrap();
    assert!(exe_plan.contains("linked drivers: clock, http, outbound"));

    // Library and Internal targets are rejected by explain_build.
    let mut lib_analysis = analysis.clone();
    lib_analysis.target = Some(Target::Lib);
    assert!(
        explain_build(&lib_analysis, "build-app", None)
            .unwrap_err()
            .contains("cannot build a library")
    );

    let mut internal_analysis = analysis;
    internal_analysis.target = Some(Target::Internal);
    assert!(
        explain_build(&internal_analysis, "build-app", None)
            .unwrap_err()
            .contains("package entry")
    );
}

#[test]
fn render_diagnostics_and_module_diagnostics_format_locations_and_levels() {
    // Trigger a semantic error with a clear line/column.
    let bad_source = "actor Main {\n  state n: int = \"wrong\"\n  on ping() -> int { n }\n}\n";
    let analysis = check(bad_source);
    assert!(!analysis.diagnostics.is_empty());
    let rendered = render_diagnostics("src/main.wings", bad_source, &analysis);
    assert!(rendered.contains("src/main.wings:2:"), "{rendered}");
    assert!(rendered.contains("error["), "{rendered}");

    // Trigger a module diagnostic from a real temporary file.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir: PathBuf = std::env::temp_dir().join(format!(
        "wings-compiler-diag-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bad.wings");
    fs::write(&file, bad_source).unwrap();

    let mod_analysis = check_file(&file);
    let mod_rendered = render_module_diagnostics(&mod_analysis);
    assert!(mod_rendered.contains("bad.wings:2:"), "{mod_rendered}");
    assert!(mod_rendered.contains("error["), "{mod_rendered}");

    let _ = fs::remove_dir_all(&dir);
}
