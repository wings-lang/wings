use wings_sema::analyze;

fn assert_error(source: &str, code: &str, fragment: &str) {
    let analysis = analyze(source);
    let found = analysis
        .diagnostics
        .iter()
        .any(|d| d.code == code && d.message.contains(fragment));
    assert!(
        found,
        "expected {code} containing {fragment:?}, got {:?}",
        analysis.diagnostics
    );
}

fn assert_clean(source: &str) {
    let analysis = analyze(source);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        analysis.diagnostics
    );
}

fn supervisor_with_params(params: &str) -> String {
    format!(
        "actor W {{ on ping {{}} }}\nsupervisor S({params}) {{\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n  child w: W()\n}}"
    )
}

#[test]
fn supervisor_constructor_parameter_checks_report_t016_t020_t004_t011() {
    let too_many = supervisor_with_params(
        "p0: int, p1: int, p2: int, p3: int, p4: int, p5: int, p6: int, p7: int, p8: int",
    );
    assert_error(&too_many, "T016", "too many parameters");

    assert_error(&supervisor_with_params("Bad: int"), "T020", "snake_case");
    assert_error(
        &supervisor_with_params("a: int, a: int"),
        "T004",
        "duplicate parameter 'a'",
    );
    assert_error(
        &supervisor_with_params("p: req"),
        "T011",
        "not supported in supervisor constructor parameters",
    );
}

#[test]
fn supervisor_constructor_parameter_expansion_limit_reports_t016() {
    let mut source = String::from("struct S0 { f: int }\nstruct S1 {");
    for i in 0..8 {
        source.push_str(&format!(" f{i}: S0,"));
    }
    source.push_str(" }\nstruct S2 {");
    for i in 0..8 {
        source.push_str(&format!(" f{i}: S1,"));
    }
    source.push_str(" }\nactor W { on ping {} }\n");
    source.push_str(
        "supervisor S(p: S2) {\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n  child w: W()\n}",
    );
    assert_error(&source, "T016", "expansion exceeds 64 total nodes");
}

#[test]
fn supervisor_strategy_restart_and_child_checks_report_t022_t020_t004_t002() {
    let base = |strategy: &str, child: &str| {
        format!(
            "actor W {{ on ping {{}} }}\nsupervisor S {{\n  {strategy}\n  max_restarts: 1\n  within: 1s\n  {child}\n}}"
        )
    };

    assert_error(
        &base("strategy: bogus", "child w: W()"),
        "T022",
        "unknown supervisor strategy",
    );
    assert_error(
        &base("", "child w: W()"),
        "T022",
        "supervisor requires a 'strategy'",
    );
    assert_error(
        "actor W { on ping {} }\nsupervisor S {\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n}",
        "T022",
        "must declare at least one child",
    );

    let mut too_many_children = String::from(
        "actor W { on ping {} }\nsupervisor S {\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n",
    );
    for i in 0..9 {
        too_many_children.push_str(&format!("  child c{i}: W()\n"));
    }
    too_many_children.push('}');
    assert_error(&too_many_children, "T022", "cannot exceed 8 children");

    assert_error(
        &base("strategy: one_for_one", "child BadName: W()"),
        "T020",
        "supervisor child names must use snake_case",
    );
    assert_error(
        &base("strategy: one_for_one", "child _: W()"),
        "T004",
        "supervisor child name cannot be '_'",
    );
    assert_error(
        &base("strategy: one_for_one", "child w: W() restart: sometimes"),
        "T022",
        "unknown child restart policy",
    );
    assert_error(
        &base("strategy: one_for_one", "child w: Missing()"),
        "T002",
        "unknown actor 'Missing'",
    );
    assert_error(
        "actor W(x: int) { on ping {} }\nsupervisor S {\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n  child w: W()\n}",
        "T013",
        "expects 1 constructor argument(s), found 0",
    );
    assert_error(
        &base("strategy: one_for_one", "child w: W()")
            .replace("max_restarts: 1", "max_restarts: -1"),
        "T022",
        "must be an integer literal",
    );
    assert_error(
        &base("strategy: one_for_one", "child w: W()").replace("within: 1s", "within: 0"),
        "T022",
        "within",
    );
}

#[test]
fn supervisor_const_and_list_arguments_evaluate_cleanly() {
    assert_clean(
        "const RESTARTS = 2\nconst WINDOW = 1000\nactor W { on ping {} }\nsupervisor S {\n  strategy: one_for_one\n  max_restarts: RESTARTS\n  within: WINDOW\n  child w: W()\n}",
    );
    assert_clean(
        "actor W(items: [int]) { on ping {} }\nsupervisor S {\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n  child w: W([1, 2])\n}",
    );
}

#[test]
fn supervisor_nesting_depth_limit_and_cycles_report_t022() {
    let mut deep = String::from("actor W { on ping {} }\n");
    for i in 0..10 {
        let child = if i == 9 {
            "W()".to_string()
        } else {
            format!("S{}()", i + 1)
        };
        deep.push_str(&format!(
            "supervisor S{i} {{\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n  child c: {child}\n}}\n"
        ));
    }
    assert_error(&deep, "T022", "supervisor nesting depth exceeds 8");

    let cycle = "supervisor Loop {\n  strategy: one_for_one\n  max_restarts: 1\n  within: 1s\n  child again: Loop()\n}";
    assert_error(cycle, "T022", "cyclic supervision tree involving 'Loop'");
}
