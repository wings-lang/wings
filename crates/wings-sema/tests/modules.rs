use std::collections::HashMap;
use std::path::{Path, PathBuf};

use wings_sema::{ModuleAnalysis, analyze_file_with};

fn analyze_virtual(entry: &str, files: &[(&str, &str)]) -> ModuleAnalysis {
    let map: HashMap<PathBuf, String> = files
        .iter()
        .map(|(path, content)| (PathBuf::from(path), (*content).to_string()))
        .collect();
    analyze_file_with(Path::new(entry), |path| {
        map.get(path)
            .cloned()
            .ok_or_else(|| format!("file not found: {}", path.display()))
    })
}

#[test]
fn imported_result_patterns_use_callee_types_not_local_instance_indices() {
    let result = analyze_virtual(
        "main.wings",
        &[
            (
                "lib.wings",
                "pub fn read() -> Result<int, str> => Result::Ok(2)",
            ),
            (
                "main.wings",
                r#"import "./lib" { read }
        fn local() -> Result<bool, int> => Result::Ok(true)
        actor Test { on run -> int => match read() {
            Result::Ok(value) => value + 1, Result::Err(error) => error.len()
        } }"#,
            ),
        ],
    );
    assert!(result.is_ok(), "{:?}", result.diagnostics);
}

#[test]
fn inferred_import_aliases_share_the_explicit_instance() {
    let result = analyze_virtual(
        "main.wings",
        &[
            (
                "lib.wings",
                "pub protocol HasId { id: int } pub fn key<T: HasId>(item: T) -> int => item.id pub enum Slot<T> { Item(T), Empty }",
            ),
            (
                "main.wings",
                r#"import "./lib" { key as read, Slot as Boxed }
        struct Job { id: int }
        actor Test { on run -> int {
            let job = Job { id: 4 }
            let item = Boxed::Item(read(job))
            match item { Boxed::Item(value) => value + read::<Job>(job), Boxed::Empty => 0 }
        } }"#,
            ),
        ],
    );
    assert!(result.is_ok(), "{:?}", result.diagnostics);
    let analysis = result.analysis.unwrap();
    assert_eq!(
        analysis
            .parsed
            .program
            .functions
            .iter()
            .filter(|function| function.name.text.starts_with("key$gx"))
            .count(),
        1
    );
}

#[test]
fn even_unused_generic_arguments_must_be_visible() {
    let result = analyze_virtual(
        "main.wings",
        &[
            (
                "lib.wings",
                "struct Secret { id: int }\npub fn phantom<T>() -> int => 1",
            ),
            (
                "main.wings",
                r#"import "./lib" { phantom }
        actor Test { on run -> int => phantom::<[Secret]>() }"#,
            ),
        ],
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|error| error.path == Path::new("main.wings")
                && error.diagnostic.message.contains("Secret"))
    );
}

#[test]
fn template_budget_is_shared_across_the_import_graph() {
    let mut main = String::new();
    let mut modules = HashMap::new();
    for index in 0..5 {
        main.push_str(&format!("import \"./unit{index}\" {{ run{index} }}\n"));
        let mut unit = format!("fn item{index}<T>() -> int => 1\npub fn run{index}() -> int {{\n");
        for first in ["int", "bool", "str"] {
            for second in ["int", "bool", "str"] {
                for third in ["int", "bool", "str"] {
                    for fourth in ["int", "bool", "str"] {
                        unit.push_str(&format!(
                            "let _ = item{index}::<({first},{second},{third},{fourth})>()\n"
                        ));
                    }
                }
            }
        }
        unit.push_str("0 }");
        modules.insert(PathBuf::from(format!("unit{index}.wings")), unit);
    }
    modules.insert(PathBuf::from("main.wings"), main);
    let result = analyze_file_with(Path::new("main.wings"), |path| Ok(modules[path].clone()));
    assert!(
        result
            .diagnostics
            .iter()
            .any(|problem| problem.diagnostic.message.contains("expansion budget")),
        "{:?}",
        result.diagnostics.first()
    );
}

#[test]
fn shared_templates_keep_definition_scope_and_validate_at_call_site() {
    let library = r#"pub protocol HasId { id: int }
        fn offset(value: int) -> int => value + 1
        pub fn get_id<T: HasId>(value: T) -> int => offset(value.id)
        pub enum Boxed<T> { Some(T), Empty }
        pub struct Job { id: int }"#;
    let main = r#"import "./lib" { Job, get_id as read, Boxed }
        import "./second" { other }
        actor Main { on run -> int {
            let boxed: Boxed<int> = Boxed::<int>::Some(read::<Job>(value: Job { id: 2 }))
            match boxed { Boxed::<int>::Some(value) => value + other(), Boxed::<int>::Empty => 0 }
        }}"#;
    let check = |lib: &str| {
        analyze_virtual(
            "main.wings",
            &[
                ("main.wings", main),
                ("lib.wings", lib),
                (
                    "second.wings",
                    r#"import "./lib" { Job, get_id }
        pub fn other() -> int => get_id::<Job>(value: Job { id: 1 })"#,
                ),
            ],
        )
    };
    let result = check(library);
    assert!(result.is_ok(), "{:?}", result.diagnostics);
    assert_eq!(
        result
            .analysis
            .unwrap()
            .parsed
            .program
            .functions
            .iter()
            .filter(|item| item.name.text.starts_with("get_id$g"))
            .count(),
        1
    );
    let invalid = check(&library.replace("HasId { id: int", "HasId { id: str"));
    assert!(
        invalid
            .diagnostics
            .iter()
            .any(|problem| problem.path == Path::new("main.wings")
                && problem.diagnostic.message.contains("HasId")
                && problem.diagnostic.span.start == main.find("<Job>").unwrap() + 1)
    );
    assert!(
        check(&library.replace("pub fn get_id", "fn get_id"))
            .diagnostics
            .iter()
            .any(|problem| problem.diagnostic.code == "M005")
    );
}

#[test]
fn reexported_templates_accept_caller_types_and_imported_bounds() {
    let result = analyze_virtual(
        "main.wings",
        &[
            ("bounds.wings", "pub protocol Named { label: str }"),
            (
                "lib.wings",
                r#"import "./bounds" { Named }
        pub fn label<T: Named>(item: T) -> str => item.label"#,
            ),
            ("export.wings", r#"pub import "./lib" { label as read }"#),
            (
                "main.wings",
                r#"import "./export" { read }
        struct Job { label: str }
        actor Main { on run -> str => read::<Job>(Job {label: "ok"}) }"#,
            ),
        ],
    );
    assert!(result.is_ok(), "{:?}", result.diagnostics);
}

#[test]
fn multi_file_import_of_pub_struct_enum_and_actor_succeeds() {
    let result = analyze_virtual(
        "app/main.wings",
        &[
            (
                "app/types.wings",
                r#"
pub struct Item { id: int, name: str }
pub enum Status { Ready(Item), Empty }
struct PrivateHelper { secret: int }
"#,
            ),
            (
                "app/worker.wings",
                r#"
import "./types" { Item, Status }

pub actor Worker {
    pub on lookup(id: int) -> Status {
        if id > 0 {
            Status::Ready(Item { id: id, name: "ok" })
        } else {
            Status::Empty
        }
    }
}
"#,
            ),
            (
                "app/main.wings",
                r#"
import "./types" { Status }
import "./worker" { Worker }

actor Main {
    state worker: pid<Worker>? = null

    on start {
        worker = spawn Worker()
    }

    on check(id: int) {
        if let w = worker {
            let _ = w.ask(lookup(id), timeout: 1s, then: on_lookup)
        }
    }

    on reply on_lookup(id: req, res: Reply<Status>) {
        match res {
            Reply::Ok(status) => {
                match status {
                    Status::Ready(item) => {
                        let _ = item.id
                    }
                    Status::Empty => {}
                }
            }
            _ => {}
        }
    }
}
"#,
            ),
        ],
    );

    assert!(result.is_ok(), "diagnostics: {:?}", result.diagnostics);
    let analysis = result.analysis.expect("merged analysis");
    assert_eq!(analysis.parsed.program.actors.len(), 2);
    assert_eq!(analysis.parsed.program.structs.len(), 2);
    assert_eq!(analysis.parsed.program.enums.len(), 1);
}

#[test]
fn importing_private_item_reports_m005() {
    let result = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "struct Secret { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Secret }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M005" && d.diagnostic.message.contains("Secret")),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn importing_missing_item_reports_m004() {
    let result = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "pub struct Present { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Missing }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M004" && d.diagnostic.message.contains("Missing")),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn missing_module_file_reports_m002() {
    let result = analyze_virtual(
        "main.wings",
        &[(
            "main.wings",
            r#"
import "./does_not_exist" { Foo }
actor Main { on run { } }
"#,
        )],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M002"),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn circular_module_imports_report_m003() {
    let result = analyze_virtual(
        "a.wings",
        &[
            (
                "a.wings",
                r#"
import "./b" { B }
pub struct A { x: int }
"#,
            ),
            (
                "b.wings",
                r#"
import "./a" { A }
pub struct B { y: int }
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M003"),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn unimported_items_are_not_visible_across_modules() {
    let result = analyze_virtual(
        "main.wings",
        &[
            (
                "types.wings",
                r#"
pub struct Allowed { x: int }
pub struct Hidden { y: int }
"#,
            ),
            (
                "main.wings",
                r#"
import "./types" { Allowed }
actor Main {
    on run -> int {
        let a = Allowed { x: 1 }
        let h = Hidden { y: 2 }
        a.x + h.y
    }
}
"#,
            ),
        ],
    );
    assert!(!result.is_ok());
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.path == Path::new("main.wings") && d.diagnostic.message.contains("Hidden")),
        "diagnostics: {:?}",
        result.diagnostics
    );
}

#[test]
fn transitive_layout_dependencies_do_not_become_imported_names() {
    let files = [
        (
            "types.wings",
            "struct Hidden { value: int }\npub struct Visible { hidden: Hidden }\n",
        ),
        (
            "main.wings",
            r#"
import "./types" { Visible }

fn leak() -> int {
    let h = Hidden { value: 1 };
    h.value
}

actor P {
    state visible: Visible = Visible { hidden: Hidden { value: 0 } }
    on read -> int { leak() }
}
"#,
        ),
    ];
    let result = analyze_virtual("main.wings", &files);
    assert!(
        result
            .diagnostics
            .iter()
            .any(|d| d.path == Path::new("main.wings")
                && d.diagnostic.code == "T002"
                && d.diagnostic.message.contains("Hidden")),
        "diagnostics: {:?}",
        result.diagnostics
    );

    let valid = analyze_virtual(
        "main.wings",
        &[
            files[0],
            (
                "main.wings",
                r#"
import "./types" { Visible }
actor P {
    on read(v: Visible) -> int { v.hidden.value }
}
"#,
            ),
        ],
    );
    assert!(valid.is_ok(), "diagnostics: {:?}", valid.diagnostics);
}

#[test]
fn duplicate_import_and_local_conflict_report_m006_and_m007() {
    let dup = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "pub struct Foo { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Foo, Foo }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(
        dup.diagnostics.iter().any(|d| d.diagnostic.code == "M006"),
        "diagnostics: {:?}",
        dup.diagnostics
    );

    let conflict = analyze_virtual(
        "main.wings",
        &[
            ("types.wings", "pub struct Foo { x: int }"),
            (
                "main.wings",
                r#"
import "./types" { Foo }
struct Foo { y: int }
actor Main { on run { } }
"#,
            ),
        ],
    );
    assert!(
        conflict
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M007"),
        "diagnostics: {:?}",
        conflict.diagnostics
    );
}

#[test]
fn private_helpers_are_isolated_across_files() {
    let result = analyze_virtual(
        "main.wings",
        &[
            (
                "a.wings",
                "pub struct Shared { x: int }\nstruct Helper { a: int }",
            ),
            (
                "b.wings",
                "pub struct Other { y: int }\nstruct Helper { b: int }",
            ),
            (
                "main.wings",
                r#"
import "./a" { Shared }
import "./b" { Other }
actor Main {
    on run -> int {
        let s = Shared { x: 1 }
        let o = Other { y: 2 }
        s.x + o.y
    }
}
"#,
            ),
        ],
    );
    assert!(result.is_ok(), "{:?}", result.diagnostics);
    assert_eq!(result.analysis.unwrap().parsed.program.structs.len(), 4);
}

#[test]
fn reexports_preserve_identity_but_identical_modules_do_not() {
    let library = "pub struct Row { id: int }\npub fn read(row: Row) -> int => row.id";
    let files = [
        ("left.wings", library),
        ("right.wings", library),
        (
            "inner.wings",
            r#"pub import "./left" { Row as Record, read }"#,
        ),
        (
            "api.wings",
            r#"pub import "./inner" { Record, read as get }"#,
        ),
    ];
    let main = r#"
import "./api" { Record as Item, get as lookup }
import "./left" { Row, Row as Same }
import "./right" { Row as Other, read }
fn check(value: Item) -> int {
    let row: Same = value
    lookup(row) + read(Other { id: 2 })
}
actor Main { on run -> int => check(Row { id: 40 }) }
"#;
    for (code, success) in [
        (main.to_owned(), true),
        (main.replace("lookup(row)", "read(row)"), false),
    ] {
        let mut graph = files.to_vec();
        graph.push(("main.wings", &code));
        let result = analyze_virtual("main.wings", &graph);
        if success {
            assert!(result.is_ok(), "{:?}", result.diagnostics);
            assert_eq!(result.analysis.unwrap().parsed.program.structs.len(), 2);
        } else {
            assert!(
                result
                    .diagnostics
                    .iter()
                    .any(|error| error.diagnostic.code == "T005"
                        && error.diagnostic.message == "expected Other, found Item"),
                "{:?}",
                result.diagnostics
            );
        }
    }
}

#[test]
fn aliases_do_not_open_other_bindings_or_private_exports() {
    for (api, main, code) in [
        (
            r#"pub import "./data" { private as get }"#,
            r#"import "./api" { get }"#,
            "M005",
        ),
        (
            r#"import "./data" { read }"#,
            r#"import "./api" { read }"#,
            "M005",
        ),
        (
            r#"pub import "./data" { read as get }"#,
            r#"import "./api" { get as call, get as call }"#,
            "M006",
        ),
        (
            r#"pub import "./data" { read }"#,
            r#"import "./api" { read as local } fn local() {}"#,
            "M007",
        ),
    ] {
        let result = analyze_virtual(
            "main.wings",
            &[
                ("data.wings", "fn private() {} pub fn read() {}"),
                ("api.wings", api),
                ("main.wings", main),
            ],
        );
        assert!(
            result
                .diagnostics
                .iter()
                .any(|error| error.diagnostic.code == code),
            "{:?}",
            result.diagnostics
        );
    }
    let result = analyze_virtual(
        "main.wings",
        &[
            ("data.wings", "pub fn read() {}"),
            (
                "main.wings",
                r#"import "./data" { read as call } fn run() { read() }"#,
            ),
        ],
    );
    assert!(!result.is_ok());
}

#[test]
fn reexported_signatures_resolve_in_the_declaring_module() {
    let result = analyze_virtual(
        "main.wings",
        &[
            ("data.wings", "pub struct Row { id: int }"),
            (
                "lib.wings",
                r#"
            import "./data" { Row as Record }
            pub enum Result { Found(Record), Missing }
            pub fn make() -> Result => Result::Found(Record { id: 42 })
        "#,
            ),
            (
                "main.wings",
                r#"
            import "./lib" { Result as Outcome, make }
            struct Row { value: bool }
            actor App { on run -> int {
                match make() {
                    Outcome::Found(row) => row.id
                    Outcome::Missing => 0
                }
            } }
        "#,
            ),
        ],
    );
    assert!(result.is_ok(), "{:?}", result.diagnostics);
}

#[test]
fn duplicate_local_names_still_fail() {
    let result = analyze_virtual(
        "main.wings",
        &[(
            "main.wings",
            "struct Row { id: int } struct Row { id: int }",
        )],
    );
    assert!(!result.is_ok());
}

#[test]
fn top_level_pub_fn_import_and_private_fn_rejection() {
    let ok = analyze_virtual(
        "app/main.wings",
        &[
            (
                "app/math.wings",
                r#"
fn helper(x: int) -> int => x * 2

pub fn clamp_double(x: int, limit: int) -> int {
    let v = helper(x)
    if v > limit { limit } else { v }
}
"#,
            ),
            (
                "app/main.wings",
                r#"
import "./math" { clamp_double }

actor Calc {
    state last: int = 0

    on compute(x: int) -> int {
        last = clamp_double(x, 100)
        last
    }
}
"#,
            ),
        ],
    );
    assert!(ok.is_ok(), "diagnostics: {:?}", ok.diagnostics);
    let analysis = ok.analysis.expect("merged analysis");
    assert_eq!(analysis.functions.len(), 2);

    let priv_err = analyze_virtual(
        "app/main.wings",
        &[
            ("app/math.wings", "fn secret(x: int) -> int => x + 1\n"),
            (
                "app/main.wings",
                "import \"./math\" { secret }\nactor A { on go -> int => secret(1) }\n",
            ),
        ],
    );
    assert!(
        priv_err
            .diagnostics
            .iter()
            .any(|d| d.diagnostic.code == "M005"),
        "diagnostics: {:?}",
        priv_err.diagnostics
    );
}

#[test]
fn merged_call_depth_diagnostic_points_to_its_own_module_and_span() {
    fn call_chain(prefix: &str, count: usize, terminal: &str) -> String {
        let mut source = String::new();
        for index in 0..count {
            let name = format!("{prefix}{index}");
            let is_pub = index == 0;
            let next = if index + 1 == count {
                terminal.to_string()
            } else {
                format!("{prefix}{}(", index + 1)
            };
            if index + 1 == count {
                source.push_str(&format!(
                    "{}{name}() -> int {{ {next} }}\n",
                    if is_pub { "pub fn " } else { "fn " }
                ));
            } else {
                source.push_str(&format!(
                    "{}{name}() -> int {{ {next}) }}\n",
                    if is_pub { "pub fn " } else { "fn " }
                ));
            }
        }
        source
    }

    let b = call_chain("g", 16, "0");
    let a = format!("import \"./b\" {{ g0 }}\n{}", call_chain("f", 17, "g0()"));
    let main = "import \"./a\" { f0 }\nactor Main { on run -> int { f0() } }\n";
    let result = analyze_virtual(
        "main.wings",
        &[("b.wings", &b), ("a.wings", &a), ("main.wings", main)],
    );

    let errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.diagnostic.code == "T017")
        .collect();
    assert_eq!(errors.len(), 1, "diagnostics: {:?}", result.diagnostics);
    let error = errors[0];
    assert_eq!(error.path, PathBuf::from("a.wings"));
    let source = &result.sources[&error.path];
    let span = error.diagnostic.span;
    assert_eq!(&source[span.start..span.end], "f0");
}

#[test]
fn deep_import_chain_is_bounded_and_attributed_to_the_import() {
    const MODULES: usize = 70;
    let mut files = Vec::new();
    for index in 0..MODULES {
        let mut source = String::new();
        if index + 1 < MODULES {
            source.push_str(&format!(
                "import \"./m{}\" {{ Item{} }}\n",
                index + 1,
                index + 1
            ));
        }
        source.push_str(&format!("pub struct Item{index} {{ x: int }}\n"));
        files.push((format!("m{index}.wings"), source));
    }
    let map: HashMap<PathBuf, String> = files
        .iter()
        .map(|(path, source)| (PathBuf::from(path), source.clone()))
        .collect();

    let result = analyze_file_with(Path::new("m0.wings"), |path| {
        map.get(path)
            .cloned()
            .ok_or_else(|| format!("file not found: {}", path.display()))
    });
    let errors: Vec<_> = result
        .diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.diagnostic.code == "M009")
        .collect();
    assert_eq!(errors.len(), 1, "diagnostics: {:?}", result.diagnostics);
    assert_eq!(errors[0].path, PathBuf::from("m64.wings"));
    assert!(
        errors[0]
            .diagnostic
            .message
            .contains("import depth exceeds 64"),
        "{:?}",
        errors[0].diagnostic
    );
    let source = &result.sources[&errors[0].path];
    let span = errors[0].diagnostic.span;
    assert_eq!(&source[span.start..span.end], "\"./m65\"");
}

#[test]
fn in_memory_project_view_analyzes_app_and_package_imports_without_disk() {
    use std::collections::BTreeMap;
    use wings_sema::analyze_project_with;
    use wings_sema::project::{ProjectView, Target};

    struct MemoryProject {
        app_root: PathBuf,
        lib_root: PathBuf,
        entry: PathBuf,
        lib_entry: PathBuf,
        target: Target,
        rpc: Vec<String>,
    }

    impl ProjectView for MemoryProject {
        fn entry(&self) -> Option<&Path> {
            Some(&self.entry)
        }

        fn target(&self) -> Option<&Target> {
            Some(&self.target)
        }

        fn rpc(&self) -> Option<&[String]> {
            Some(&self.rpc)
        }

        fn owner_root(&self, path: &Path) -> Option<&Path> {
            if path.starts_with(&self.app_root) {
                Some(&self.app_root)
            } else if path.starts_with(&self.lib_root) {
                Some(&self.lib_root)
            } else {
                None
            }
        }

        fn library_entries(&self) -> Vec<&Path> {
            vec![self.lib_entry.as_path()]
        }

        fn package_keys(&self) -> BTreeMap<&Path, Vec<&str>> {
            BTreeMap::from([
                (self.app_root.as_path(), Vec::new()),
                (self.lib_root.as_path(), vec!["math"]),
            ])
        }

        fn resolve(&self, from: &Path, spec: &str) -> Result<PathBuf, String> {
            if spec == "@math" {
                return Ok(self.lib_entry.clone());
            }
            Ok(wings_sema::project::resolve_import_path(from, spec))
        }
    }

    let project = MemoryProject {
        app_root: PathBuf::from("/mem/app"),
        lib_root: PathBuf::from("/mem/lib"),
        entry: PathBuf::from("/mem/app/main.wings"),
        lib_entry: PathBuf::from("/mem/lib/lib.wings"),
        target: Target::App("Main".into()),
        rpc: vec!["add".into()],
    };
    let sources = HashMap::from([
        (
            project.entry.clone(),
            r#"import "@math" { plus_one }
actor Main {
    state count: int = 0
    pub on add(x: int) -> int {
        count = plus_one(x)
        return count
    }
}
"#
            .to_string(),
        ),
        (
            project.lib_entry.clone(),
            "pub fn plus_one(x: int) -> int { return x + 1 }\n".to_string(),
        ),
    ]);

    let result = analyze_project_with(
        &project.entry,
        &project,
        |path| {
            sources
                .get(path)
                .cloned()
                .ok_or_else(|| format!("missing virtual source: {}", path.display()))
        },
        None,
    );
    assert!(result.is_ok(), "diagnostics: {:?}", result.diagnostics);
    let analysis = result.analysis.expect("in-memory analysis");
    assert_eq!(analysis.target, Some(Target::App("Main".into())));
    assert_eq!(
        analysis.rpc.as_deref(),
        Some(["add".to_string()].as_slice())
    );
}
