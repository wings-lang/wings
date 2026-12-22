use wings_sema::analyze;

#[test]
fn warns_when_side_effect_precedes_explicit_fail_on_same_path() {
    let src = r#"
actor Peer {
    pub on ping {}
}
actor Caller {
    pub on bad(p: pid<Peer>) {
        p.tell(ping)
        fail("boom")
    }
    pub on mutually_exclusive(p: pid<Peer>, ok: bool) {
        if ok {
            p.tell(ping)
        } else {
            fail("no effect")
        }
    }
}
"#;
    let analysis = analyze(src);
    let warnings: Vec<_> = analysis
        .diagnostics
        .iter()
        .filter(|d| d.is_warning())
        .collect();
    assert_eq!(warnings.len(), 1, "{:?}", analysis.diagnostics);
    assert_eq!(warnings[0].code, "W001");
    assert!(warnings[0].related_span.is_some());
    assert!(analysis.diagnostics.iter().all(|d| !d.is_error()));
}

#[test]
fn warns_on_silently_discarded_result_unless_explicitly_ignored() {
    let src = r#"
fn fallible(x: int) -> Result<int, str> {
    if x < 0 { Result::Err("neg") } else { Result::Ok(x) }
}
fn caller(x: int) -> int {
    fallible(x)
    let _ = fallible(x)
    0
}
"#;
    let analysis = analyze(src);
    let warnings: Vec<_> = analysis
        .diagnostics
        .iter()
        .filter(|d| d.is_warning())
        .collect();
    assert_eq!(warnings.len(), 1, "{:?}", analysis.diagnostics);
    assert_eq!(warnings[0].code, "W002");
    assert!(analysis.diagnostics.iter().all(|d| !d.is_error()));
}
