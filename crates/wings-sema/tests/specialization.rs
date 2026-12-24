use wings_sema::analyze;

#[test]
fn arguments_bind_once_to_concrete_function_parameters() {
    let declaration = "fn label(this: str, prefix: str = \"#\", count: int = 2) -> str => prefix + this + count.to_str()";
    for call in [
        "text.label()",
        "text |> label(count: 1)",
        "label(count: 1, this: text)",
    ] {
        let source = format!("{declaration}\nfn test_call(text: str) -> str => {call}");
        assert!(analyze(&source).diagnostics.is_empty(), "{source}");
    }
    for call in [
        "text.label(this: text)",
        "text.label(count: 1, count: 2)",
        "text.label(other: 0)",
        "text.label(count: true)",
        "label(count: 2)",
        "label(this: text, text)",
        "text.trim(other: 1)",
    ] {
        let source = format!("{declaration}\nfn test_call(text: str) -> str => {call}");
        assert!(!analyze(&source).diagnostics.is_empty(), "{source}");
    }
    for invalid in [
        "fn len(this: str) -> int => 0",
        "fn bad(this: int = 0) -> int => this",
        "fn bad(arg: int = true) -> int => arg",
        "fn bad(arg: int = gc()) -> int => arg",
    ] {
        assert!(!analyze(invalid).diagnostics.is_empty(), "{invalid}");
    }
}

#[test]
fn generic_functions_bind_named_arguments_to_parameters() {
    let declaration = "fn pick<T>(value: T, fallback: T) -> T => value";
    for call in [
        "pick(value: 1, fallback: 2)",
        "pick(fallback: 2, value: 1)",
        "pick::<int>(value: 1, fallback: 2)",
        "pick::<int>(fallback: 2, value: 1)",
    ] {
        let source = format!("{declaration}\nfn test_call() -> int => {call}");
        assert!(analyze(&source).diagnostics.is_empty(), "{source}");
    }
    for call in [
        "pick(value: 1, fallback: true)",
        "pick(value: 1)",
        "pick(value: 1, other: 2)",
        "pick(value: 1, value: 2)",
        "pick(value: 1, 2)",
    ] {
        let source = format!("{declaration}\nfn test_call() -> int => {call}");
        assert!(!analyze(&source).diagnostics.is_empty(), "{source}");
    }
    let shared = analyze(&format!(
        "{declaration}\nfn test_call() -> int => pick(value: 1, fallback: 2) + pick(fallback: 3, value: 4)"
    ));
    assert!(shared.diagnostics.is_empty(), "{:?}", shared.diagnostics);
    assert_eq!(
        shared
            .parsed
            .program
            .functions
            .iter()
            .filter(|item| item.name.text.starts_with("pick$g"))
            .count(),
        1
    );
    let distinct = "fn first<T, U>(left: T, right: U) -> T => left";
    for call in [
        "first(right: true, left: 1)",
        "first::<int, bool>(right: true, left: 1)",
    ] {
        let source = format!("{distinct}\nfn test_call() -> int => {call}");
        assert!(analyze(&source).diagnostics.is_empty(), "{source}");
    }
}

#[test]
fn trailing_reply_patterns_are_exhaustive_and_use_the_target_signature() {
    let source = r#"
actor Worker { pub on compute -> int => 42 }
actor Client {
  state result = 0
  on start(delta: int) {
    let worker = spawn Worker()
    let request = worker.ask(compute, timeout: 1s) then {
      Reply::Ok(value) => { result = value + 1 },
      Reply::Timeout => { result = -1 },
      Reply::Cancelled => { result = -2 },
      Reply::Dead => { result = -3 },
      Reply::Failed(_) => { result = -4 }
    }
    request.cancel()
  }
}"#;
    let analysis = analyze(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    assert_eq!(analysis.parsed.program.actors[1].handlers.len(), 2);
    for invalid in [
        source.replace("Reply::Dead => { result = -3 },", ""),
        source.replace("value + 1", "value + delta"),
        source.replace("value + 1", "value.len()"),
        source.replace("timeout: 1s", "timeout: 1s, then: other"),
    ] {
        assert!(!analyze(&invalid).diagnostics.is_empty(), "{invalid}");
    }
}

#[test]
fn conditional_bindings_are_scoped_and_checked_in_order() {
    for body in [
        "if let item = items[0] && item { item } else { 0 }",
        "if let item = items[0] && item > 0 { item } else { item }",
        "if let item = items[0] && let item = items[1] { item } else { 0 }",
        "if let item = items[0] && next > 0 && let next = items[1] { next } else { 0 }",
        "while let item = items[0] { break }; item",
        "while let item = 1 { break }; 0",
    ] {
        let source = format!("actor Test {{ on run(items: [int]) -> int {{ {body} }} }}");
        assert!(!analyze(&source).diagnostics.is_empty(), "{body}");
    }
}

#[test]
fn typed_json_uses_static_result_types_and_rejects_unsupported_shapes() {
    let valid = analyze(
        r#"
        struct Record { values: [int], note: str? }
        fn read(text: str) -> Result<str, str> {
            let record = json::decode::<Record>(text)?
            Result::Ok(json::encode(record).render())
        }
        actor Test { on run { let result = read("{}") } }
    "#,
    );
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);
    for expr in [
        "json::decode::<bytes>(text)",
        "json::decode::<[pid]>(text)",
        "json::decode::<int>(true)",
        "json::decode(text)",
        "json::decode::<str>()",
        "json::encode(#{ 1: 2 })",
        "json::encode(b\"bad\")",
        "json::encode([])",
    ] {
        let source = format!("actor Test {{ on run(text: str) {{ let result = {expr} }} }}");
        assert!(!analyze(&source).diagnostics.is_empty(), "{expr}");
    }
}

#[test]
fn inline_callbacks_bind_inferred_parameters_and_reject_mutation_or_escape() {
    let valid = analyze(
        r#"
fn identity<T>(item: T) -> T => item
actor Test {
    state amount = 2
    on run(items: [int]) -> int {
        let values = items.map(|amount| identity(amount)).filter(|item| item > amount)
        values.fold(0, |acc, item| acc + item)
    }
}"#,
    );
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);
    for body in [
        "items.map(|value| if true { amount = value; value } else { 0 })",
        "items.map(|value| return value)",
        "items.filter(|value| value)",
        "items.any(|value| value)",
        "items.all(|value, other| true)",
        "items.find()",
        "items.min(0)",
        "[true].max()",
        "[true].sort()",
        "items.sort(1)",
        "[\"hi\"].sum()",
        "#{}.values()",
        "items.map(|x, x| x)",
        "items.fold(0, |total, item| true)",
        "items.map(|value| self.tell(noop))",
        "self.tell(noop(|value| value))",
        "items.map(|item| item).fold(0, |x, x| x)",
    ] {
        let source = format!(
            "actor Test {{ state amount = 0 on noop {{}} on run(items: [int]) {{ let ignored = {body} }} }}"
        );
        assert!(!analyze(&source).diagnostics.is_empty(), "{body}");
    }
}

#[test]
fn collection_callbacks_are_typed_and_cannot_escape() {
    let source = r#"actor Test { on sum(delta: int) -> int {
        let add = |item: int| capture(delta: int) -> int { item + delta }
        let keep = |item: int| -> bool { item > 0 }
        let sum = |acc: int, item: int| -> int { acc + item }
        let entry = |acc: int, key: int, item: int| -> int { acc + key + item }
        let table: map<int, int> = #{ 2: 3 }
        let items: [int] = [1, 2, 3]
        items.filter(keep).map(add).fold(table.fold(0, entry), sum)
    }}"#;
    let result = analyze(source);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    for invalid in [
        "items.filter(add)",
        "items.map(sum)",
        "items.fold(0, add)",
        "items.map(unknown)",
        "[add]",
        "add",
    ] {
        assert!(
            !analyze(&source.replace(
                "items.filter(keep).map(add).fold(table.fold(0, entry), sum)",
                invalid
            ))
            .diagnostics
            .is_empty()
        );
    }
}

#[test]
fn inferred_calls_constructors_and_patterns_share_instances() {
    let checked = analyze(
        r#"
enum Boxed<T> { Value(T), Empty }
fn single<T>(item: T) -> [T] => [item]
fn empty<T>() -> [T] => []
fn first<T>(items: [T], fallback: T) -> T => match items { [x, .._] => x, [] => fallback }
fn identity<T>(item: T) -> T => item
fn nested<T>(item: T) -> T => identity(item)
actor Example {
    on run(text: str) -> int {
        let numbers = single(int::parse(text) ?? 0)
        let other = single::<int>(1)
        let blank: [str] = empty()
        let missing: Boxed<int> = Boxed::Empty
        let picked = Boxed::Value(first(numbers, nested(1)))
        match picked { Boxed::Value(value) => value, Boxed::Empty => 0 }
    }
}"#,
    );
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    assert_eq!(
        checked
            .parsed
            .program
            .functions
            .iter()
            .filter(|item| item.name.text.starts_with("single$g"))
            .count(),
        1
    );
    assert_eq!(checked.parsed.program.enums.len(), 1);
}

#[test]
fn inference_requires_unique_arguments_and_preserves_constraints() {
    for invalid in [
        "enum Boxed<T> { Value(T), Empty } actor Test { on run { let item = Boxed::Empty } }",
        "fn choose<T>(a: T, b: T) -> T => a actor Test { on run { let value = choose(1, true) } }",
        "fn empty<T>() -> [T] => [] actor Test { on run { let value = empty() } }",
    ] {
        let result = analyze(invalid);
        assert!(
            result
                .diagnostics
                .iter()
                .any(|error| error.message.contains("::<T>")),
            "{invalid}: {:?}",
            result.diagnostics
        );
    }
    let result = analyze(
        "protocol Ident { id: int } fn key<T: Ident>(item: T) -> int => item.id actor Test { on run -> int => key(1) }",
    );
    assert!(
        result
            .diagnostics
            .iter()
            .any(|error| error.message.contains("protocol"))
    );
}

#[test]
fn nested_instances_are_registered_before_their_containers() {
    let result = analyze(
        r#"
enum Item<T> { Value(T) }
struct Delivery { status: Result<Item<int>, str> }
fn identity<T>(value: T) -> T => value
actor P {
    on get -> int => identity::<int>(42)
}
"#,
    );
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
}

#[test]
fn inline_context_is_explicit_and_type_checked() {
    let source = r#"actor Echo {
        state count = 0
        on double(value: int) -> int => value * 2
        on run(delta: int) {
            let plus = |value: int| capture(delta: int) -> int { value + delta }
            let values = [for value in [1, 2, 3] if value > 1 => plus(value)]
            for value in values { count += value }
            let request = self.ask(double(count), timeout: 1s, then: |id: req, delta: int, res: Reply<int>| {
                count += delta
            })
        }
    }"#;
    let result = analyze(source);
    assert!(result.diagnostics.is_empty(), "{:?}", result.diagnostics);
    assert_eq!(result.parsed.program.actors[0].handlers.len(), 3);
    for invalid in [
        source.replace("capture(delta: int)", ""),
        source.replace("delta: int, res", "delta: str, res"),
        source.replace("value + delta", "delta = value; delta"),
    ] {
        assert!(!analyze(&invalid).diagnostics.is_empty(), "{invalid}");
    }
}

#[test]
fn concrete_instances_and_propagation() {
    let analysis = analyze(
        r#"
protocol Named { label: str }
struct Job { label: str, count: int }
enum Boxed<T> { Value(T), Empty }
fn label<T: Named>(item: T) -> str => item.label
fn single<T>(item: T) -> [T] => [item]
fn checked(value: int) -> Result<int, str> {
    if value < 0 { Result::Err("negative") } else { Result::Ok(value) }
}
fn add(value: int) -> Result<int, str> => Result::Ok(checked(value)? + 1)
actor Check {
    on run -> int {
        let job = Job { label: "demo", count: 1 }
        let names = single::<str>(label::<Job>(job))
        let nums = single::<int>(job.count)
        let item: Boxed<int> = Boxed::<int>::Value(40)
        match item {
            Boxed::<int>::Value(value) => value,
            Boxed::<int>::Empty => 0
        }
    }
}
"#,
    );
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
}

#[test]
fn result_propagation_checks_the_error_type_exactly() {
    let source = r#"
fn parse(value: int) -> Result<int, str> => Result::Ok(value)
fn render(value: int) -> Result<str, str> => Result::Ok((parse(value)?).to_str())
actor Example {
    state calls = 0
    on run(value: int) -> Result<bool, str> {
        calls += 1
        Result::Ok((render(value)?).is_empty())
    }
}"#;
    let checked = analyze(source);
    assert!(checked.diagnostics.is_empty(), "{:?}", checked.diagnostics);
    for error in ["int", "str?"] {
        let invalid = source.replace("Result<bool, str>", &format!("Result<bool, {error}>"));
        assert!(
            analyze(&invalid)
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("identical error types"))
        );
    }
}

#[test]
fn nullable_propagation_is_separate_from_result_and_reply() {
    let valid = analyze(
        r#"
fn number(value: str?) -> int? => (value?).len()
fn optional_pid(value: pid?) -> pid? => value?
fn optional_request(value: req?) -> req? => value?
fn other(value: req?) -> int? { let id = value?; 1 }
actor Example { on run(value: str) -> str? => (int::parse(value)?).to_str() }
"#,
    );
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);
    for invalid in [
        "fn run(value: int?) -> int => value?",
        "fn run(value: int?) -> Result<int, str> => Result::Ok(value?)",
        "fn run(value: Result<int, str>) -> int? => value?",
        "fn run(value: Reply<int>) -> int? => value?",
        "fn run(value: int) -> int? => value?",
    ] {
        assert!(
            analyze(invalid)
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("nullable")),
            "{invalid}"
        );
    }
}

#[test]
fn invalid_specializations_are_rejected() {
    for (source, message) in [
        ("fn bad(x: int) -> int => x?", "requires a Result"),
        ("fn bad(x: Result<int>) -> int => 0", "two type arguments"),
        (
            "fn id<T>(x: T) -> T => x\nfn bad() -> int => id::<int, str>(1)",
            "number of generic",
        ),
        (
            "protocol HasId { id: int }\nstruct User { id: str }\nfn size<T: HasId>(x: T) -> int => 1\nfn bad(x: User) -> int => size::<User>(x)",
            "does not satisfy",
        ),
        (
            "fn grow<T>(x: T) -> int => grow::<[T]>([x])\nfn bad() -> int => grow::<int>(1)",
            "limit exceeded",
        ),
    ] {
        let analysis = analyze(source);
        assert!(
            analysis
                .diagnostics
                .iter()
                .any(|diag| diag.message.contains(message)),
            "{:?}",
            analysis.diagnostics
        );
    }
}

#[test]
fn list_comprehension_infers_element_type_and_supports_binding_chains() {
    let valid = analyze(
        r#"
struct User { name: str, score: int? }
actor Comp {
    on scores(users: [User]) -> [int] {
        let passing = [for user in users if let score = user.score && score >= 60 => score]
        let empty: [int] = [for x in [] => x]
        let doubled = [for x in [1, 2, 3] if x > 1 => x * 2]
        if !passing.is_empty() { passing } else if !empty.is_empty() { empty } else { doubled }
    }
}
"#,
    );
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);

    for invalid in [
        "actor P { on f(xs: [int]) -> [int] => [for x in xs => x: int] }",
        "actor P { on f(xs: [int]) -> [int] => [for x in xs if x => x] }",
        "actor P { on f(xs: [int]) -> [int] => [for x in xs if let y = x => y] }",
        "actor P { on f -> [int] { let bad = [for x in [] => x]; bad } }",
    ] {
        assert!(
            !analyze(invalid).diagnostics.is_empty(),
            "expected error for `{invalid}`"
        );
    }
}

#[test]
fn map_missing_key_assign_checks_lvalue_path_and_types() {
    let valid = analyze(
        r#"
struct Cfg { counts: map<int, int> }
actor Tracker {
    state cfg: Cfg = Cfg { counts: #{} }
    on touch(id: int) -> int {
        cfg.counts[id] ??= 0
        var local: map<str, int> = #{}
        local["k"] ??= 1
        local["k"] = 2
        (cfg.counts[id] ?? 0) + (local["k"] ?? 0)
    }
}
"#,
    );
    assert!(valid.diagnostics.is_empty(), "{:?}", valid.diagnostics);

    for invalid in [
        "actor P { on f() { var x: int? = null; x ??= 1 } }",
        "actor P { on f() { let m: map<int, int> = #{}; m[1] ??= 0 } }",
        "actor P { on f() { var xs: [int] = [1]; xs[0] ??= 2 } }",
        "struct Cfg { counts: map<int, int> }\nactor P { on f() { let cfg = Cfg { counts: #{} }; cfg.counts[1] ??= 0 } }",
        "actor P { on f() { var m: map<int, int> = #{}; m[\"bad\"] ??= 0 } }",
        "actor P { on f() { var m: map<int, int> = #{}; m[1] ??= \"bad\" } }",
    ] {
        assert!(
            !analyze(invalid).diagnostics.is_empty(),
            "expected error for `{invalid}`"
        );
    }
}
