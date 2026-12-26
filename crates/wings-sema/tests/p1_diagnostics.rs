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

#[test]
fn warns_on_provable_resource_handle_misuse_and_allows_valid_patterns() {
    let src = r#"
actor Peer {
    pub on work -> int => 1
    pub on ping {}
}
actor Bad {
    pub on dup_reply -> int {
        let h = defer_reply()
        let _ = h.reply(1)
        let _ = h.reply(2)
        h
    }
    pub on drop_reply {
        let _ = defer_reply()
    }
    pub on overwrite_req(p: pid<Peer>) {
        var r = p.ask(work, timeout: 1s, then: done)
        r = p.ask(work, timeout: 1s, then: done)
        let _ = r.cancel()
    }
    pub on reuse_timer(p: pid<Peer>) {
        let t = p.send_after(10ms, ping)
        let _ = t.cancel()
        let _ = t.cancel()
    }
    on reply done(_id: req, _res: Reply<int>) {}
}
"#;
    let analysis = analyze(src);
    let codes: Vec<&str> = analysis
        .diagnostics
        .iter()
        .filter(|d| d.is_warning())
        .map(|d| d.code)
        .collect();
    assert!(codes.contains(&"W003"), "{:?}", analysis.diagnostics);
    assert!(codes.contains(&"W004"), "{:?}", analysis.diagnostics);
    assert!(codes.contains(&"W005"), "{:?}", analysis.diagnostics);
    for d in analysis.diagnostics.iter().filter(|d| d.is_warning()) {
        assert!(d.related_span.is_some(), "expected related span on {d:?}");
    }
}

#[test]
fn deferred_lifetime_example_has_no_handle_warnings() {
    let src = include_str!("../../../examples/deferred-lifetime.wings");
    let analysis = analyze(src);
    let warnings: Vec<_> = analysis
        .diagnostics
        .iter()
        .filter(|d| d.is_warning())
        .collect();
    assert!(warnings.is_empty(), "{warnings:?}");
}
