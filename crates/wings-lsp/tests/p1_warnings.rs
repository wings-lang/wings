mod support;

use support::{URI, open, query_at, server};

#[test]
fn publishes_effect_fault_and_unused_result_warnings_with_severity_two() {
    let mut srv = server();
    let text = r#"
actor Peer {
    pub on ping {}
}
fn fallible(x: int) -> Result<int, str> {
    if x < 0 { Result::Err("neg") } else { Result::Ok(x) }
}
actor Caller {
    pub on run(p: pid<Peer>, x: int) {
        fallible(x)
        let _ = fallible(x)
        p.tell(ping)
        fail("boom")
    }
}
"#;
    let responses = open(&mut srv, URI, 1, text);
    let diags = responses[0]["params"]["diagnostics"].as_array().unwrap();
    let w001 = diags.iter().find(|d| d["code"] == "W001").unwrap();
    assert_eq!(w001["severity"], 2);
    assert!(w001["relatedInformation"].as_array().unwrap().len() == 1);

    let w002 = diags.iter().find(|d| d["code"] == "W002").unwrap();
    assert_eq!(w002["severity"], 2);
}

#[test]
fn hover_explains_propagate_vs_fail_semantics() {
    let mut srv = server();
    let text = concat!(
        "fn check(x: int) -> Result<int, str> { Result::Ok(x) }\n",
        "fn run(x: int) -> Result<int, str> {\n",
        "    let v = check(x)?\n",
        "    if v < 0 { fail(\"bad\") }\n",
        "    Result::Ok(v)\n",
        "}\n",
    );
    open(&mut srv, URI, 1, text);
    let q_offset = text.find('?').unwrap();
    let q_hover = query_at(&mut srv, "textDocument/hover", text, q_offset);
    let q_val = q_hover["result"]["contents"]["value"].as_str().unwrap();
    assert!(q_val.contains("commits candidate actor state"), "{q_val}");

    let f_offset = text.find("fail(").unwrap();
    let f_hover = query_at(&mut srv, "textDocument/hover", text, f_offset);
    let f_val = f_hover["result"]["contents"]["value"].as_str().unwrap();
    assert!(
        f_val.contains("rolls back uncommitted candidate state"),
        "{f_val}"
    );
}

#[test]
fn hover_marks_missing_dependency_handlers_as_unknown_not_effect_free() {
    let mut srv = server();
    let text = concat!(
        "import \"./missing_dep\" { helper }\n",
        "actor Svc {\n",
        "    pub on check -> int { 1 }\n",
        "}\n",
    );
    open(&mut srv, URI, 1, text);
    let offset = text.find("check").unwrap();
    let hover = query_at(&mut srv, "textDocument/hover", text, offset);
    let val = hover["result"]["contents"]["value"].as_str().unwrap();
    assert!(val.contains("mode: unknown"), "{val}");
    assert!(val.contains("unknown(missing-dependencies)"), "{val}");
    assert!(!val.contains("effects: none"), "{val}");
}

#[test]
fn publishes_resource_handle_warnings_with_related_information() {
    let mut srv = server();
    let text = r#"
actor Peer {
    pub on work -> int => 1
}
actor Bad {
    pub on dup -> int {
        let h = defer_reply()
        let _ = h.reply(1)
        let _ = h.reply(2)
        h
    }
    pub on overwrite(p: pid<Peer>) {
        var r = p.ask(work, timeout: 1s, then: done)
        r = p.ask(work, timeout: 1s, then: done)
        let _ = r.cancel()
    }
    on reply done(_id: req, _res: Reply<int>) {}
}
"#;
    let responses = open(&mut srv, URI, 1, text);
    let diags = responses[0]["params"]["diagnostics"].as_array().unwrap();
    let w003 = diags.iter().find(|d| d["code"] == "W003").unwrap();
    assert_eq!(w003["severity"], 2);
    assert_eq!(w003["relatedInformation"].as_array().unwrap().len(), 1);
    let w004 = diags.iter().find(|d| d["code"] == "W004").unwrap();
    assert_eq!(w004["severity"], 2);
    assert_eq!(w004["relatedInformation"].as_array().unwrap().len(), 1);
}
