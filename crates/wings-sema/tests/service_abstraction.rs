use std::collections::HashMap;
use std::path::{Path, PathBuf};

use wings_sema::{EffectKind, analyze, analyze_file_with, summarize_analysis};

fn assert_error_contains(src: &str, code: &str, needle: &str) {
    let analysis = analyze(src);
    assert!(
        analysis
            .diagnostics
            .iter()
            .any(|d| d.is_error() && d.code == code && d.message.contains(needle)),
        "expected {code} containing {needle:?}, got {:?}",
        analysis.diagnostics
    );
}

#[test]
fn preserves_protocol_fields_and_local_service_variable() {
    let src = r#"
pub protocol HasId { id: int }
pub fn key<T: HasId>(item: T) -> int => item.id

struct Item { id: int }

pub service UserStore {
  pub on put(key: str, value: str) -> bool
  pub on get(key: str) -> str
}

actor MemoryStore impl UserStore {
  pub on get(key: str) -> str { "ok" }
  pub on put(key: str, value: str) -> bool { true }
}

actor UserService(store: pid<UserStore>) {
  state store_pid = store
  pub on ping {
    let item = Item { id: 7 }
    let _ = key(item)
  }
}

actor Main {
  pub on run {
    let store = spawn MemoryStore()
    let service = spawn UserService(store)
    service.tell(ping)
  }
}
"#;
    let analysis = analyze(src);
    let errors: Vec<_> = analysis
        .diagnostics
        .iter()
        .filter(|d| d.is_error())
        .collect();
    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
}

#[test]
fn rejects_invalid_service_declarations_and_spawn() {
    // Mixing field inside service
    let mixed = r#"
service Bad {
  id: int
  pub on get(k: str) -> str
}
"#;
    let a = analyze(mixed);
    assert!(
        a.diagnostics
            .iter()
            .any(|d| d.message.contains("cannot declare fields")),
        "{:?}",
        a.diagnostics
    );

    // Body on service message
    let with_body = r#"
service Bad {
  pub on get(k: str) -> str { k }
}
"#;
    let a = analyze(with_body);
    assert!(
        a.diagnostics
            .iter()
            .any(|d| d.message.contains("cannot have a body")),
        "{:?}",
        a.diagnostics
    );

    // Spawning a service directly
    let spawn_svc = r#"
service UserStore {
  pub on get(k: str) -> str
}
actor Main {
  pub on run {
    let _ = spawn UserStore()
  }
}
"#;
    assert_error_contains(spawn_svc, "T002", "cannot spawn service 'UserStore'");

    // Using a struct in pid<...>
    let struct_pid = r#"
struct NotAnActor { id: int }
actor Main(x: pid<NotAnActor>) {}
"#;
    assert_error_contains(struct_pid, "T002", "requires an actor or service");
}

#[test]
fn rejects_unimplemented_injection_out_of_contract_calls_and_illegal_conversions() {
    // Implicitly matching handlers without `impl UserStore` must be rejected.
    let no_impl = r#"
service UserStore {
  pub on get(k: str) -> str
}
actor SneakyStore {
  pub on get(k: str) -> str { k }
}
actor UserService(store: pid<UserStore>) {
  state s = store
}
actor Main {
  pub on run {
    let st = spawn SneakyStore()
    let _ = spawn UserService(st)
  }
}
"#;
    assert_error_contains(no_impl, "T005", "does not implement service 'UserStore'");

    // Calling a concrete-only message on pid<UserStore> must fail.
    let extra_msg = r#"
service UserStore {
  pub on get(k: str) -> str
}
actor MemoryStore impl UserStore {
  pub on set_delay(ms: int) {}
  pub on get(k: str) -> str { k }
}
actor UserService(store: pid<UserStore>) {
  state s = store
  pub on slow {
    s.tell(set_delay(10))
  }
}
"#;
    assert_error_contains(
        extra_msg,
        "T018",
        "message 'set_delay' is not declared on service 'UserStore'",
    );

    // Bare pid cannot be injected into pid<UserStore>.
    let bare_pid = r#"
service UserStore {
  pub on get(k: str) -> str
}
actor UserService(store: pid<UserStore>) {
  state s = store
}
actor Main {
  pub on run(raw: pid) {
    let _ = spawn UserService(raw)
  }
}
"#;
    assert_error_contains(bare_pid, "T005", "expected pid<UserStore>, found pid");

    // Reverse narrowing pid<UserStore> -> pid<MemoryStore> is rejected.
    let narrow = r#"
service UserStore {
  pub on get(k: str) -> str
}
actor MemoryStore impl UserStore {
  pub on get(k: str) -> str { k }
}
actor ConcreteConsumer(store: pid<MemoryStore>) {
  state s = store
}
actor UserService(store: pid<UserStore>) {
  state s = store
  pub on run {
    let _ = spawn ConcreteConsumer(s)
  }
}
"#;
    assert_error_contains(
        narrow,
        "T005",
        "expected pid<MemoryStore>, found pid<UserStore>",
    );

    // Supported positions: nullable pid<S>?, struct fields, and map values.
    let usable = analyze(
        r#"
service S { pub on ping }
struct Deps { primary: pid<S>, backup: pid<S>? }
actor A {
  state s: pid<S>? = null
  state m: map<str, pid<S>> = #{}
  on check_null -> bool => s == null
}
"#,
    );
    assert!(
        usable.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        usable.diagnostics
    );
    // Structs containing pid<S> remain non-transferable across message boundaries.
    assert_error_contains(
        r#"
service S { pub on ping }
struct Deps { primary: pid<S> }
actor A { pub on take(d: Deps) {} }
"#,
        "T011",
        "not supported in message parameters",
    );
    // Disallowed positions: list, map key, message param, equality.
    assert_error_contains(
        "service S { pub on ping }\nactor A { state s: [pid<S>] = [] }",
        "T002",
        "cannot be stored in a list",
    );
    assert_error_contains(
        "service S { pub on ping }\nactor A { state m: map<pid<S>, int> = #{} }",
        "T002",
        "map key",
    );
    assert_error_contains(
        "service S { pub on ping }\nactor A { pub on take(s: pid<S>) {} }",
        "T011",
        "not supported in message parameters",
    );
    assert_error_contains(
        "service S { pub on ping }\nactor A(a: pid<S>, b: pid<S>) { state sa = a; state sb = b; pub on eq -> bool { sa == sb } }",
        "T015",
        "cannot be compared",
    );
}

#[test]
fn rejects_signature_drift_even_when_unused() {
    // Missing message
    assert_error_contains(
        r#"
service UserStore {
  pub on put(k: str, v: str) -> bool
  pub on get(k: str) -> str
}
actor Bad impl UserStore {
  pub on put(k: str, v: str) -> bool { true }
}
"#,
        "T023",
        "does not implement message 'get' required by service 'UserStore'",
    );

    // Private message
    assert_error_contains(
        r#"
service UserStore {
  pub on get(k: str) -> str
}
actor Bad impl UserStore {
  on get(k: str) -> str { k }
}
"#,
        "T023",
        "must be 'pub on' to implement service 'UserStore'",
    );

    // Mode mismatch (one-way vs request)
    assert_error_contains(
        r#"
service UserStore {
  pub on notify(msg: str)
}
actor Bad impl UserStore {
  pub on notify(msg: str) -> bool { true }
}
"#,
        "T023",
        "mismatched mode for service 'UserStore'",
    );

    // Parameter order/type mismatch
    assert_error_contains(
        r#"
service UserStore {
  pub on put(k: str, v: int) -> bool
}
actor Bad impl UserStore {
  pub on put(k: int, v: str) -> bool { true }
}
"#,
        "T023",
        "mismatched parameters for service 'UserStore'",
    );

    // Reply type mismatch
    assert_error_contains(
        r#"
service UserStore {
  pub on get(k: str) -> str
}
actor Bad impl UserStore {
  pub on get(k: str) -> int { 1 }
}
"#,
        "T023",
        "mismatched reply type for service 'UserStore'",
    );

    // Non-transferable handle in service signature
    assert_error_contains(
        r#"
service BadService {
  pub on leak(r: req)
}
"#,
        "T011",
        "not transferable in service message parameters",
    );
}

#[test]
fn cross_module_pub_service_matches_by_declaration_identity() {
    let mut files: HashMap<PathBuf, String> = HashMap::new();
    files.insert(
        PathBuf::from("/proj/store_a.wings"),
        r#"
pub service Store {
  pub on get(k: str) -> str
}
"#
        .into(),
    );
    files.insert(
        PathBuf::from("/proj/store_b.wings"),
        r#"
pub service Store {
  pub on get(k: str) -> str
}
"#
        .into(),
    );
    files.insert(
        PathBuf::from("/proj/service.wings"),
        r#"
import "./store_a.wings" { Store }
pub actor UserService(store: pid<Store>) {
  state s = store
  pub on ping {
    let _ = s.ask(get("k"), timeout: 10ms, then: done)
  }
  on reply done(_id: req, _res: Reply<str>) {}
}
"#
        .into(),
    );
    // Good: implements Store from store_a
    files.insert(
        PathBuf::from("/proj/main_ok.wings"),
        r#"
import "./store_a.wings" { Store as StoreA }
import "./service.wings" { UserService }
actor MemStore impl StoreA {
  pub on get(k: str) -> str { k }
}
actor Main {
  pub on run {
    let st = spawn MemStore()
    let svc = spawn UserService(st)
    svc.tell(ping)
  }
}
"#
        .into(),
    );
    // Bad: implements Store from store_b (same name, different declaration identity!)
    files.insert(
        PathBuf::from("/proj/main_bad.wings"),
        r#"
import "./store_b.wings" { Store as StoreB }
import "./service.wings" { UserService }
actor WrongStore impl StoreB {
  pub on get(k: str) -> str { k }
}
actor Main {
  pub on run {
    let st = spawn WrongStore()
    let svc = spawn UserService(st)
    svc.tell(ping)
  }
}
"#
        .into(),
    );

    let ok = analyze_file_with(Path::new("/proj/main_ok.wings"), |p| {
        files
            .get(p)
            .cloned()
            .ok_or_else(|| format!("missing {}", p.display()))
    });
    assert!(ok.is_ok(), "expected ok, got {:?}", ok.diagnostics);

    let bad = analyze_file_with(Path::new("/proj/main_bad.wings"), |p| {
        files
            .get(p)
            .cloned()
            .ok_or_else(|| format!("missing {}", p.display()))
    });
    assert!(
        bad.diagnostics.iter().any(|d| d.diagnostic.code == "T005"
            && d.diagnostic.message.contains("does not implement service")),
        "expected T005 identity mismatch, got {:?}",
        bad.diagnostics
    );
}

#[test]
fn caller_effects_summary_does_not_attribute_backend_hostcall() {
    let src = r#"
service UserStore {
  pub on get(k: str) -> str
}
actor RealStore impl UserStore {
  state pending: ReplyTo<str>? = null
  pub on get(k: str) -> str {
    let h = defer_reply()
    pending = h
    let _ = hostcall_async("io.store", b"", 100ms, then: done)
    h
  }
  on reply done(_id: req, _res: Reply<bytes>) {
    if let h = pending {
      pending = null
      let _ = h.reply("ok")
    }
  }
}
actor UserService(store: pid<UserStore>) {
  state s = store
  pub on load(k: str) {
    let _ = s.ask(get(k), timeout: 50ms, then: on_done)
  }
  on reply on_done(_id: req, _res: Reply<str>) {}
}
"#;
    let analysis = analyze(src);
    let summaries = summarize_analysis(&analysis, false);
    let load = summaries
        .iter()
        .find(|s| s.actor == "UserService" && s.handler == "load")
        .expect("missing UserService.load summary");
    assert!(
        load.effects
            .iter()
            .any(|e| matches!(e.kind, EffectKind::Ask))
    );
    assert!(
        !load
            .effects
            .iter()
            .any(|e| matches!(e.kind, EffectKind::HostIo { .. })),
        "caller summary must not inherit backend hostcall: {:?}",
        load.effects
    );
}

#[test]
fn service_impl_checks_visibility_mode_signature_and_missing_messages() {
    let conforming = r#"
service UserStore {
  pub on put(k: str, v: str) -> bool
  pub on get(k: str) -> str?
  pub on notify(msg: str)
}
actor MemoryStore impl UserStore {
  state data: map<str, str> = #{}
  pub on put(k: str, v: str) -> bool { data[k] = v; true }
  pub on get(k: str) -> str? { data.get(k) }
  pub on notify(msg: str) {}
}
"#;
    let analysis = analyze(conforming);
    assert!(
        analysis.diagnostics.iter().all(|d| !d.is_error()),
        "{:?}",
        analysis.diagnostics
    );

    let broken = r#"
service UserStore {
  pub on put(k: str, v: str) -> bool
  pub on get(k: str) -> str?
  pub on notify(msg: str)
}
actor BrokenStore impl UserStore {
  on put(k: str, v: str) -> bool { true }
  pub on get(k: int) -> str? { null }
  pub on notify(msg: str) -> bool { true }
}
"#;
    assert_error_contains(
        broken,
        "T023",
        "handler 'put' in actor 'BrokenStore' must be 'pub on'",
    );
    assert_error_contains(
        broken,
        "T023",
        "handler 'get' in actor 'BrokenStore' has mismatched parameters",
    );
    assert_error_contains(
        broken,
        "T023",
        "handler 'notify' in actor 'BrokenStore' has mismatched mode",
    );

    let missing = r#"
service UserStore {
  pub on put(k: str, v: str) -> bool
  pub on get(k: str) -> str?
}
actor IncompleteStore impl UserStore {
  pub on put(k: str, v: str) -> bool { true }
}
"#;
    assert_error_contains(missing, "T023", "does not implement message 'get'");
}

#[test]
fn service_contract_rejects_nested_non_transferable_types_consistently() {
    // Direct handle in service parameter.
    assert_error_contains(
        "service Bad { pub on leak(r: req) }",
        "T011",
        "not transferable in service message parameters",
    );

    // Non-transferable field nested inside a struct (param and reply).
    let nested_struct = r#"
struct Wrap {
  handle: req,
}
service Bad {
  pub on send_wrap(w: Wrap)
  pub on get_wrap -> Wrap
}
actor Impl impl Bad {
  pub on send_wrap(w: Wrap) {}
  pub on get_wrap -> Wrap { fail("x") }
}
"#;
    assert_error_contains(
        nested_struct,
        "T011",
        "Wrap is not transferable in service message parameters",
    );
    assert_error_contains(
        nested_struct,
        "T011",
        "Wrap is not transferable as a service message reply",
    );
    assert_error_contains(
        nested_struct,
        "T023",
        "uses non-transferable parameter type 'Wrap'",
    );
    assert_error_contains(
        nested_struct,
        "T023",
        "uses non-transferable reply type 'Wrap'",
    );

    // Non-transferable field nested inside an enum variant and inside containers.
    let nested_enum_and_container = r#"
enum Payload {
  Empty,
  Hold(timer),
}
struct Boxed {
  items: [Payload],
}
service Bad {
  pub on take_enum(p: Payload)
  pub on take_list(xs: [Payload])
  pub on take_opt(b: Boxed?)
  pub on take_map(m: map<str, Payload>)
}
actor Impl impl Bad {
  pub on take_enum(p: Payload) {}
  pub on take_list(xs: [Payload]) {}
  pub on take_opt(b: Boxed?) {}
  pub on take_map(m: map<str, Payload>) {}
}
"#;
    for ty in ["Payload", "[Payload]", "Boxed?", "map<str, Payload>"] {
        assert_error_contains(
            nested_enum_and_container,
            "T011",
            &format!("{ty} is not transferable in service message parameters"),
        );
        assert_error_contains(
            nested_enum_and_container,
            "T023",
            &format!("uses non-transferable parameter type '{ty}'"),
        );
    }
}
