mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};
use wings_lsp::Server;

use support::{has_code, notification, open, position_json, query, request, server};

const MAIN: &str = "file:///wings-lsp-test/main.wings";
const MATH: &str = "file:///wings-lsp-test/math.wings";
const PROGRAM: &str = "import \"./math\" { square }\nactor Main { on run -> int => square(3) }";
const LIB: &str =
    "fn hidden() -> int => 1\npub fn square(x: int) -> int => x * x\npub fn other() -> int => 0";

struct Project(PathBuf);

impl Project {
    fn new() -> Self {
        static ID: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wings-lsp-{}-{}",
            std::process::id(),
            ID.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn write(&self, name: &str, text: &str) {
        fs::write(self.0.join(name), text).unwrap();
    }

    fn uri(&self, name: &str) -> String {
        format!("file://{}/{name}", self.0.display())
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn diagnostics<'data>(messages: &'data [Value], uri: &str) -> &'data Value {
    &messages
        .iter()
        .find(|message| message["params"]["uri"] == uri)
        .unwrap_or_else(|| panic!("no diagnostics for {uri}: {messages:?}"))["params"]["diagnostics"]
}

fn rename(server: &mut Server, uri: &str, text: &str, name: &str, new_name: &str) -> Value {
    server.handle(&request(json!(2), "textDocument/rename", json!({
        "textDocument":{"uri":uri}, "position":position_json(text, text.rfind(name).unwrap()), "newName":new_name
    }))).remove(0)
}

#[test]
fn extension_calls_and_argument_labels_follow_the_export() {
    let mut server = server();
    let lib = "pub fn scale(this: int, factor: int = 2) -> int => this * factor";
    let main = "import \"./math\" { scale }\nactor Main { on run(value: int) -> int => value.scale(factor: 3).scale() }";
    open(&mut server, MATH, 1, lib);
    assert_eq!(
        diagnostics(&open(&mut server, MAIN, 1, main), MAIN),
        &json!([])
    );
    for (name, replacement, references) in [("scale", "multiply", 3), ("factor", "amount", 1)] {
        let column = main.lines().last().unwrap().find(name).unwrap() as u32;
        let definition = query(&mut server, "textDocument/definition", MAIN, 1, column);
        assert_eq!(definition["result"]["uri"], MATH, "{definition}");
        assert_eq!(
            definition["result"]["range"]["start"],
            position_json(lib, lib.find(name).unwrap())
        );
        let edits = rename(&mut server, MAIN, main, name, replacement);
        assert_eq!(
            edits["result"]["changes"][MAIN].as_array().map(Vec::len),
            Some(references),
            "{edits}"
        );
        assert_eq!(
            edits["result"]["changes"][MATH].as_array().map(Vec::len),
            Some(if name == "scale" { 1 } else { 2 }),
            "{edits}"
        );
    }
    let invalid = server.handle(&notification("textDocument/didChange", json!({
        "textDocument":{"uri":MATH,"version":2},"contentChanges":[{"text":lib.replace("factor", "amount")}]
    })));
    assert!(
        diagnostics(&invalid, MAIN)
            .to_string()
            .contains("unknown parameter"),
        "{invalid:?}"
    );
}

#[test]
fn generic_workspace_edits_keep_type_arguments_and_recheck_dependents() {
    let mut server = server();
    let lib = "pub fn identity<T>(value: T) -> T => value";
    let main = "import \"./math\" { identity }\nactor Main { on run -> int => identity::<int>(3) }";
    open(&mut server, MATH, 1, lib);
    assert_eq!(
        diagnostics(&open(&mut server, MAIN, 1, main), MAIN),
        &json!([])
    );
    let target = query(&mut server, "textDocument/definition", MAIN, 1, 31);
    assert_eq!(target["result"]["uri"], MATH, "{target}");
    let edits = rename(&mut server, MAIN, main, "identity", "same");
    assert_eq!(
        edits["result"]["changes"][MAIN].as_array().map(Vec::len),
        Some(2),
        "{edits}"
    );
    assert_eq!(
        edits["result"]["changes"][MATH].as_array().map(Vec::len),
        Some(1)
    );
    let mut samples = vec![];
    for version in 2..=51 {
        let text = if version % 2 == 0 {
            "pub fn identity<T>(value: T) -> bool => true"
        } else {
            lib
        };
        let change = notification(
            "textDocument/didChange",
            json!({"textDocument":{"uri":MATH,"version":version},"contentChanges":[{"text":text}]}),
        );
        let start = std::time::Instant::now();
        let messages = server.handle(&change);
        samples.push(start.elapsed());
        assert_eq!(
            has_code(diagnostics(&messages, MAIN), "T005"),
            version % 2 == 0,
            "{messages:?}"
        );
    }
    samples.sort();
    eprintln!(
        "two-file workspace refresh: median {:?}, p95 {:?}",
        samples[25], samples[47]
    );
}

#[test]
fn overlays_update_importers_and_closing_restores_missing_imports() {
    let mut server = server();
    let missing = open(&mut server, MAIN, 1, PROGRAM);
    assert!(has_code(diagnostics(&missing, MAIN), "M002"));
    let ok = open(&mut server, MATH, 1, LIB);
    assert_eq!(diagnostics(&ok, MAIN), &json!([]));
    let change = |version, text: &str| {
        notification(
            "textDocument/didChange",
            json!({
                "textDocument":{"uri":MATH,"version":version},"contentChanges":[{"text":text}]
            }),
        )
    };
    let private = server.handle(&change(2, &LIB.replace("pub fn square", "fn square")));
    assert!(has_code(diagnostics(&private, MAIN), "M005"));
    assert!(server.handle(&change(1, LIB)).is_empty());
    assert_eq!(
        diagnostics(&server.handle(&change(3, LIB)), MAIN),
        &json!([])
    );
    let closed = server.handle(&notification(
        "textDocument/didClose",
        json!({"textDocument":{"uri":MATH}}),
    ));
    assert_eq!(diagnostics(&closed, MATH), &json!([]));
    assert!(has_code(diagnostics(&closed, MAIN), "M002"));
}

#[test]
fn queries_resolve_imports_without_exposing_other_declarations() {
    let mut server = server();
    open(&mut server, MATH, 1, LIB);
    assert_eq!(
        diagnostics(&open(&mut server, MAIN, 1, PROGRAM), MAIN),
        &json!([])
    );
    for (line, source) in PROGRAM.lines().enumerate() {
        let column = source.find("square").unwrap() as u32;
        let definition = query(
            &mut server,
            "textDocument/definition",
            MAIN,
            line as u32,
            column,
        );
        assert_eq!(definition["result"]["uri"], MATH, "{definition}");
        assert_eq!(
            definition["result"]["range"]["start"],
            position_json(LIB, LIB.find("square").unwrap())
        );
        let hover = query(&mut server, "textDocument/hover", MAIN, line as u32, column);
        assert!(
            hover["result"]["contents"]["value"]
                .as_str()
                .unwrap()
                .starts_with("square:")
        );
    }
    let items = query(&mut server, "textDocument/completion", MAIN, 1, 30);
    let labels: Vec<_> = items["result"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap())
        .collect();
    assert!(labels.contains(&"square"));
    assert!(!labels.contains(&"hidden") && !labels.contains(&"other") && !labels.contains(&"x"));
    let symbols = server.handle(&request(
        json!(1),
        "textDocument/documentSymbol",
        json!({"textDocument":{"uri":MAIN}}),
    ));
    assert_eq!(symbols[0]["result"].as_array().unwrap().len(), 2);
    assert!(query(&mut server, "textDocument/definition", MAIN, 0, 3)["result"].is_null());
}

#[test]
fn rename_stops_at_explicit_aliases_and_completion_uses_local_names() {
    let mut server = server();
    let api = "file:///wings-lsp-test/api.wings";
    let exports = r#"pub import "./math" { square as calculate }"#;
    let program =
        "import \"./api\" { calculate as run_it }\nactor Main { on run -> int => run_it(3) }";
    open(&mut server, MATH, 1, LIB);
    open(&mut server, api, 1, exports);
    assert_eq!(
        diagnostics(&open(&mut server, MAIN, 1, program), MAIN),
        &json!([])
    );
    let definition = query(&mut server, "textDocument/definition", MAIN, 0, 19);
    assert_eq!(definition["result"]["uri"], api, "{definition}");
    let items = query(&mut server, "textDocument/completion", MAIN, 1, 30);
    let items = items["result"]["items"].as_array().unwrap();
    assert!(items.iter().any(|item| item["label"] == "run_it"));
    assert!(
        !items
            .iter()
            .any(|item| matches!(item["label"].as_str(), Some("square" | "calculate")))
    );
    for (uri, source, old, expected) in [
        (MATH, LIB, "square", [1, 1, 0]),
        (api, exports, "calculate", [0, 1, 1]),
        (MAIN, program, "run_it", [0, 0, 2]),
    ] {
        let response = rename(&mut server, uri, source, old, "renamed");
        let changes = &response["result"]["changes"];
        assert_eq!(
            [MATH, api, MAIN].map(|file| changes[file].as_array().map_or(0, Vec::len)),
            expected,
            "{response}"
        );
    }
}

#[test]
fn references_and_rename_deduplicate_across_roots_and_detect_conflicts() {
    let mut server = server();
    let other = "file:///wings-lsp-test/second.wings";
    open(&mut server, MATH, 1, LIB);
    open(&mut server, MAIN, 1, PROGRAM);
    open(&mut server, other, 1, &PROGRAM.replace("Main", "Second"));
    let references = query(&mut server, "textDocument/references", MATH, 1, 7);
    assert_eq!(
        references["result"].as_array().unwrap().len(),
        5,
        "{references}"
    );
    let renamed = rename(&mut server, MAIN, PROGRAM, "square", "squared");
    for (uri, count) in [(MATH, 1), (MAIN, 2), (other, 2)] {
        let edits = &renamed["result"]["changes"][uri];
        assert_eq!(edits.as_array().map(Vec::len), Some(count), "{renamed}");
        assert!(
            edits
                .as_array()
                .unwrap()
                .iter()
                .all(|edit| edit["newText"] == "squared")
        );
    }
    open(
        &mut server,
        other,
        2,
        &format!("{PROGRAM}\nfn squared() -> int => 0"),
    );
    let conflict = rename(&mut server, MATH, LIB, "square", "squared");
    assert_eq!(conflict["error"]["code"], -32602, "{conflict}");
}

#[test]
fn package_definition_uses_the_library_entry_and_its_overlay() {
    let project = Project::new();
    fs::create_dir(project.0.join("math")).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    project.write(
        "wings.json",
        &json!({"name":"example", "kind":"app", "wings":version,
        "entry":"main.wings", "start":"Main", "dependencies":{"util":{"path":"math"}}})
        .to_string(),
    );
    project.write(
        "math/wings.json",
        &json!({"name":"math", "kind":"lib", "wings":version,
        "entry":"lib.wings"})
        .to_string(),
    );
    let text = PROGRAM.replace("./math", "@util");
    project.write("main.wings", &text);
    project.write("math/lib.wings", LIB);
    let main = project.uri("main.wings");
    let math = project.uri("math/lib.wings");
    let mut server = server();
    assert_eq!(
        diagnostics(&open(&mut server, &main, 1, &text), &main),
        &json!([])
    );
    let column = text.find("square").unwrap() as u32;
    let definition = query(&mut server, "textDocument/definition", &main, 0, column);
    assert_eq!(definition["result"]["uri"], math);
    let changed = open(&mut server, &math, 1, "");
    assert!(has_code(diagnostics(&changed, &main), "M004"));
}

#[test]
fn project_indexes_unopened_importers_and_reloads_disk_dependencies() {
    let project = Project::new();
    project.write(
        "wings.json",
        &json!({"name":"test", "kind":"app", "wings":env!("CARGO_PKG_VERSION"),
            "entry":"main.wings", "start":"Main"})
        .to_string(),
    );
    project.write("main.wings", PROGRAM);
    project.write("math.wings", LIB);
    let main = project.uri("main.wings");
    let math = project.uri("math.wings");
    let mut server = server();
    open(&mut server, &math, 1, LIB);
    let edits = rename(&mut server, &math, LIB, "square", "multiply_self");
    assert_eq!(
        edits["result"]["changes"][&main].as_array().map(Vec::len),
        Some(2),
        "{edits}"
    );
    open(&mut server, &main, 1, PROGRAM);
    project.write("math.wings", "");
    let refresh = notification(
        "workspace/didChangeWatchedFiles",
        json!({"changes":[{"uri":math, "type":2}]}),
    );
    assert!(server.handle(&refresh).is_empty());
    let closed = server.handle(&notification(
        "textDocument/didClose",
        json!({"textDocument":{"uri":math}}),
    ));
    assert!(has_code(diagnostics(&closed, &main), "M004"));
    project.write("math.wings", LIB);
    assert_eq!(diagnostics(&server.handle(&refresh), &main), &json!([]));
    project.write("wings.json", "{");
    let saved = server.handle(&notification(
        "textDocument/didSave",
        json!({"textDocument":{"uri":main}}),
    ));
    assert!(has_code(diagnostics(&saved, &main), "M010"));
}

#[test]
fn disk_uris_percent_encode_unicode_and_spaces_and_report_transitive_errors() {
    let project = Project::new();
    let mut server = server();
    let main = project.uri("main.wings");
    let library = project.uri("%E6%95%B0%20a.wings");
    project.write(
        "数 a.wings",
        &format!("import \"./base\" {{ Base }}\n{LIB}"),
    );
    project.write("base.wings", "pub actor Base { state bad: int = false }");
    let program = PROGRAM.replace("./math", "./数 a");
    let messages = open(&mut server, &main, 1, &program);
    assert!(has_code(
        diagnostics(&messages, &project.uri("base.wings")),
        "T005"
    ));
    let target = query(&mut server, "textDocument/definition", &main, 1, 30);
    assert_eq!(target["result"]["uri"], library, "{target}");
    let fixed = open(&mut server, &library, 1, LIB);
    assert_eq!(diagnostics(&fixed, &project.uri("base.wings")), &json!([]));
}

#[test]
fn reexported_generic_and_callback_track_unsaved_library_signatures() {
    let project = Project::new();
    fs::create_dir(project.0.join("lib")).unwrap();
    let version = env!("CARGO_PKG_VERSION");
    project.write("wings.json", &json!({"name":"demo", "kind":"app", "wings":version, "entry":"main.wings", "start":"Main", "dependencies":{"tools":{"path":"lib"}}}).to_string());
    project.write(
        "lib/wings.json",
        &json!({"name":"tools", "kind":"lib", "wings":version,"entry":"lib.wings"}).to_string(),
    );
    project.write(
        "lib/lib.wings",
        "pub import \"./worker\" { identity, Worker }",
    );
    let source =
        "pub fn identity<T>(value: T) -> T => value\npub actor Worker { pub on read -> int => 1 }";
    let text = "import \"@tools\" { identity, Worker }\nactor Main { on get -> int => identity(3)\non boot { let worker = spawn Worker()\nlet _ = worker.ask(read(), timeout: 1s, then: done) }\non reply done(_id: req, _result: Reply<int>) {} }";
    project.write("main.wings", text);
    project.write("lib/worker.wings", source);
    let entry = project.uri("main.wings");
    let lib = project.uri("lib/worker.wings");
    let mut server = server();
    assert_eq!(
        diagnostics(&open(&mut server, &entry, 1, text), &entry),
        &json!([])
    );
    let position = text.lines().nth(1).unwrap().find("identity").unwrap() as u32;
    let definition = query(&mut server, "textDocument/definition", &entry, 1, position);
    assert_eq!(definition["result"]["uri"], lib, "{definition}");
    let edit = rename(&mut server, &entry, text, "identity", "same");
    for path in [&entry, &project.uri("lib/lib.wings"), &lib] {
        assert!(edit["result"]["changes"][path].is_array(), "{edit}");
    }
    let changed = source.replace("-> int => 1", "-> bool => true");
    let messages = open(&mut server, &lib, 2, &changed);
    let errors = diagnostics(&messages, &entry);
    assert!(!errors.as_array().unwrap().is_empty(), "{messages:?}");
    assert_eq!(errors[0]["range"]["start"]["line"], 3);
    project.write("lib/worker.wings", &changed);
    let saved = server.handle(&notification(
        "textDocument/didSave",
        json!({"textDocument":{"uri":lib}}),
    ));
    let published = saved
        .iter()
        .find(|message| message["params"]["uri"] == entry)
        .map_or(errors, |message| &message["params"]["diagnostics"]);
    let checked = wings_sema::module::analyze_input(&project.0, false);
    let expected: Vec<_> = checked.diagnostics.iter().filter(|item| item.path == checked.entry).map(|item| {
        let diagnostic = &item.diagnostic;
        json!({
            "code": diagnostic.code,
            "severity": if diagnostic.is_error() { 1 } else { 2 },
            "message": diagnostic.message,
            "range": {"start":position_json(text,diagnostic.span.start),"end":position_json(text,diagnostic.span.end)},
            "source":"wings"
        })
    }).collect();
    assert_eq!(published, &json!(expected));
    project.write("lib/worker.wings", source);
    let fixed = server.handle(&notification(
        "textDocument/didChange",
        json!({
            "textDocument":{"uri":lib,"version":3},"contentChanges":[{"text":source}]
        }),
    ));
    assert_eq!(diagnostics(&fixed, &entry), &json!([]));
    let saved = server.handle(&notification(
        "textDocument/didSave",
        json!({"textDocument":{"uri":lib}}),
    ));
    assert!(saved.iter().all(|message| message["params"]["uri"] != entry
        || message["params"]["diagnostics"] == json!([])));
    assert!(!wings_sema::module::analyze_input(&project.0, false).has_errors());
}
