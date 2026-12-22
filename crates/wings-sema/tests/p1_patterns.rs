use wings_sema::analyze;

#[test]
fn tuple_enum_exhaustiveness_reports_concrete_missing_witness() {
    let ok = analyze(
        r#"
enum Phase { Idle, Ready }
enum Event { Open, Close }
fn step(phase: Phase, event: Event) -> Phase {
    match (phase, event) {
        (Phase::Idle, Event::Open) => Phase::Ready
        (Phase::Ready, Event::Open) => Phase::Ready
        (_, Event::Close) => Phase::Idle
    }
}
"#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    let missing = analyze(
        r#"
enum Phase { Idle, Ready }
enum Event { Open, Close }
fn step(phase: Phase, event: Event) -> Phase {
    match (phase, event) {
        (Phase::Idle, Event::Open) => Phase::Ready
        (_, Event::Close) => Phase::Idle
    }
}
"#,
    );
    assert!(
        missing
            .diagnostics
            .iter()
            .any(|d| d.code == "T005" && d.message.contains("(Phase::Ready, Event::Open)")),
        "expected concrete missing witness '(Phase::Ready, Event::Open)', got {:?}",
        missing.diagnostics
    );
}

#[test]
fn struct_nested_patterns_and_guarded_arm_non_exhaustiveness() {
    let ok = analyze(
        r#"
enum Kind { A, B }
struct Frame { kind: Kind, payload: bytes }
fn handle(f: Frame) -> int {
    match f {
        Frame { kind: Kind::A, payload: <<1:u8, _:bytes>> } => 1
        Frame { kind: Kind::A, .. } => 2
        Frame { kind: Kind::B, .. } => 3
    }
}
"#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);

    let guarded = analyze(
        r#"
enum Phase { Idle, Ready }
fn check(p: Phase, flag: bool) -> int {
    match p {
        Phase::Idle => 0
        Phase::Ready if flag => 1
    }
}
"#,
    );
    assert!(
        guarded
            .diagnostics
            .iter()
            .any(|d| d.code == "T005" && d.message.contains("Phase::Ready")),
        "guarded arm must not prove exhaustiveness: {:?}",
        guarded.diagnostics
    );
}

#[test]
fn int_range_patterns_cover_bounds_const_empty_and_unreachable() {
    let exhaustive = analyze(
        r#"
const MID = 100
fn bucket(x: int) -> int {
    match x {
        ..0 => -1
        0..MID => 0
        MID.. => 1
    }
}
"#,
    );
    assert!(
        exhaustive.diagnostics.is_empty(),
        "{:?}",
        exhaustive.diagnostics
    );

    let empty = analyze(
        r#"
fn f(x: int) -> int {
    match x {
        5..5 => 1
        _ => 0
    }
}
"#,
    );
    assert!(
        empty
            .diagnostics
            .iter()
            .any(|d| d.code == "T005" && d.message.contains("empty")),
        "{:?}",
        empty.diagnostics
    );

    let covered = analyze(
        r#"
fn f(x: int) -> int {
    match x {
        0..=10 => 1
        3..=5 => 2
        _ => 0
    }
}
"#,
    );
    assert!(
        covered
            .diagnostics
            .iter()
            .any(|d| d.code == "T005" && d.message.contains("unreachable")),
        "{:?}",
        covered.diagnostics
    );
}

#[test]
fn let_else_condition_chain_accepts_optional_and_irrefutable_binding() {
    let ok = analyze(
        r#"
fn check(opt: int?, id: int) -> int {
    let current = opt && current == id else { return -1 }
    let doubled = current * 2 && doubled > 10 else { return 0 }
    doubled
}
"#,
    );
    assert!(ok.diagnostics.is_empty(), "{:?}", ok.diagnostics);
}
