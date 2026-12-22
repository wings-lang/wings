use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use wings_compiler::{build, build_app, check, check_file};

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "wings-batch7-{tag}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn const_evaluation_and_error_diagnostics() {
    let ok = check(
        r#"
        const BASE = 100
        const TOTAL: duration = 100ms + 50ms
        const DOUBLE: int = BASE * 2 + (1 << 3)
        const ENABLED: bool = DOUBLE > 200 && TOTAL == 150ms && !false
        actor A {
            on read -> int {
                if ENABLED { DOUBLE } else { 0 }
            }
        }
        "#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    let cycle = check(
        r#"
        const A = B + 1
        const B = A + 1
        actor X { on f -> int => A }
        "#,
    );
    assert!(
        cycle
            .diagnostics
            .iter()
            .any(|d| d.message.contains("cyclic const")),
        "{:?}",
        cycle.diagnostics
    );

    let overflow = check(
        r#"
        const BIG = 9223372036854775807 + 1
        actor X { on f -> int => BIG }
        "#,
    );
    assert!(
        overflow
            .diagnostics
            .iter()
            .any(|d| d.message.contains("overflow")),
        "{:?}",
        overflow.diagnostics
    );

    let div0 = check(
        r#"
        const BAD = 10 / 0
        actor X { on f -> int => BAD }
        "#,
    );
    assert!(
        div0.diagnostics
            .iter()
            .any(|d| d.message.contains("division by zero")),
        "{:?}",
        div0.diagnostics
    );

    let bad_shift = check(
        r#"
        const BAD = 1 << 64
        actor X { on f -> int => BAD }
        "#,
    );
    assert!(
        bad_shift
            .diagnostics
            .iter()
            .any(|d| d.message.contains("shift")),
        "{:?}",
        bad_shift.diagnostics
    );
}

#[test]
fn type_aliases_enforce_req_and_map_rules_and_reject_cycles() {
    let ok = check(
        r#"
        type SessionId = int
        type WorkerPid = pid<Worker>
        type Routing = map<SessionId, WorkerPid>
        actor Worker {
            on ping -> int => 1
        }
        actor Router {
            state table: Routing = #{}
            on put(id: SessionId, w: WorkerPid) -> int {
                table = table.set(id, w)
                table.len()
            }
        }
        "#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    let cycle = check(
        r#"
        type A = B
        type B = A
        actor X { state x: A = 0 }
        "#,
    );
    assert!(
        cycle
            .diagnostics
            .iter()
            .any(|d| d.message.contains("cyclic type alias")),
        "{:?}",
        cycle.diagnostics
    );

    let req_alias_in_struct = check(
        r#"
        type Pending = req
        struct Bad { id: Pending }
        actor X { on f {} }
        "#,
    );
    assert!(
        req_alias_in_struct
            .diagnostics
            .iter()
            .any(|d| d.message.contains("req")),
        "{:?}",
        req_alias_in_struct.diagnostics
    );

    let map_alias_in_msg = check(
        r#"
        type Table = map<int, int>
        actor X { on recv(t: Table) {} }
        "#,
    );
    assert!(
        map_alias_in_msg
            .diagnostics
            .iter()
            .any(|d| d.message.contains("map")),
        "{:?}",
        map_alias_in_msg.diagnostics
    );

    let nullable_map_val = check(
        r#"
        actor X { state m: map<int, int?> = #{} }
        "#,
    );
    assert!(
        nullable_map_val
            .diagnostics
            .iter()
            .any(|d| d.message.contains("map value")),
        "{:?}",
        nullable_map_val.diagnostics
    );

    let map_eq = check(
        r#"
        actor X {
            state a: map<int, int> = #{}
            state b: map<int, int> = #{}
            on cmp -> bool => a == b
        }
        "#,
    );
    assert!(
        map_eq.diagnostics.iter().any(|d| d.code == "T015"),
        "{:?}",
        map_eq.diagnostics
    );
}

#[test]
fn cross_file_pub_const_and_pub_type_imports_work_and_private_items_fail() {
    let dir = TempDir::new("imports");
    fs::write(
        dir.0.join("shared.wings"),
        r#"
        pub const TIMEOUT = 250ms
        const HIDDEN = 10
        pub type SessionId = int
        type SecretId = int
        "#,
    )
    .unwrap();
    let main_path = dir.0.join("main.wings");
    fs::write(
        &main_path,
        r#"
        import "./shared.wings" { TIMEOUT, SessionId }
        actor App {
            on info(id: SessionId) -> int => id + TIMEOUT.as_ms()
        }
        "#,
    )
    .unwrap();
    let ok = check_file(&main_path);
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    let bad_path = dir.0.join("bad.wings");
    fs::write(
        &bad_path,
        r#"
        import "./shared.wings" { HIDDEN, SecretId }
        actor App { on info(id: SecretId) -> int => id + HIDDEN }
        "#,
    )
    .unwrap();
    let bad = check_file(&bad_path);
    assert!(!bad.diagnostics.is_empty());
}

#[test]
fn bitwise_precedence_nested_generics_and_bytes_ops_compile_to_aot() {
    let dir = TempDir::new("aot");
    let source = r#"
        type Table = map<int, pid<Worker>>
        const MASK = (1 << 4) | (1 << 2)

        actor Worker {
            on ping -> int => 1
        }

        actor Codec {
            state routes: Table = #{}
            state names: map<str, str> = #{"init": "ok"}
            state buf = b"abcdef"

            on bits(x: int) -> int {
                let a = x & MASK ^ 3 | 1
                let b = (a << 2) >> 1
                b
            }

            on slice_concat(start: int, end: int) -> bytes {
                let head = buf[start..end]
                let tail = b"!"
                head + tail
            }

            on route(id: int, w: pid<Worker>) -> int {
                let prev = routes
                routes = routes.set(id, w)
                let keep = if id > 0 { routes } else { #{} }
                var sum = 0
                for (k, _) in keep {
                    sum += k
                }
                prev.len() + sum
            }

            on lookup(k: str) -> str {
                names = names.set(k, k + "!")
                names.get(k) ?? "missing"
            }

            on reply done(_: req, res: Reply<pid<Worker>>) {
                match res {
                    Reply::Ok(_) => {}
                    _ => {}
                }
            }
        }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let out = dir.0.join("codec-app");
    build_app(&analysis, &out).unwrap();
    assert!(out.join("bundle.json").is_file());
}

#[test]
fn non_chaining_comparisons_are_rejected() {
    let bad = check(
        r#"
        actor A {
            on f(a: int, b: int, c: int) -> bool => a < b < c
        }
        "#,
    );
    assert!(
        bad.diagnostics
            .iter()
            .any(|d| d.message.contains("chained comparison")),
        "{:?}",
        bad.diagnostics
    );
}

#[test]
fn section9_session_single_inflight_example_compiles_cleanly() {
    let dir = TempDir::new("section9");
    let source = include_str!("../../../examples/session-single-inflight.wings");
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    let out = dir.0.join("session-app");
    build_app(&analysis, &out).unwrap();
    assert!(out.join("bundle.json").is_file());
}

#[test]
fn single_actor_with_map_and_const_builds() {
    let dir = TempDir::new("single-map");
    let source = r#"
        const LIMIT = 10
        actor Store {
            state data: map<str, int> = #{}
            on put(k: str, v: int) -> int {
                data = data.set(k, v + LIMIT)
                data.get(k) ?? -1
            }
            on del(k: str) -> int {
                data = data.remove(k)
                data.len()
            }
        }
    "#;
    let analysis = check(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    build(&analysis, &dir.0.join("store")).unwrap();
}
