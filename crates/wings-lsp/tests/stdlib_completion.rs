mod support;

use support::{open_clean, query_at, server};

#[test]
fn member_completion_restricts_join_to_string_lists() {
    let text = "actor Main { on run(words: [str]) -> str => words.join(\",\") }";
    let mut server = server();
    open_clean(&mut server, text);
    let response = query_at(
        &mut server,
        "textDocument/completion",
        text,
        text.find("join").unwrap(),
    );
    let items = response["result"]["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .any(|item| item["detail"] == "[str].join(str) -> str")
    );
    assert!(
        items
            .iter()
            .any(|item| item["detail"] == "[T].len() -> int")
    );
    let method = query_at(
        &mut server,
        "textDocument/hover",
        text,
        text.find("join").unwrap(),
    );
    assert!(
        method["result"]["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("[str].join(str) -> str")
    );
}

#[test]
fn member_completion_hides_join_on_non_string_lists() {
    let text = "actor Main { on run(nums: [int]) -> int => nums.len() }";
    let mut server = server();
    open_clean(&mut server, text);
    let response = query_at(
        &mut server,
        "textDocument/completion",
        text,
        text.find("len").unwrap(),
    );
    let items = response["result"]["items"].as_array().unwrap();
    assert!(!items.iter().any(|item| item["label"] == "join"));
    assert!(
        items
            .iter()
            .any(|item| item["detail"] == "[T].len() -> int")
    );
}

#[test]
fn builtin_effect_signatures_match_sema_definitions() {
    let text = "actor Main { on run() {} }";
    let mut server = server();
    open_clean(&mut server, text);
    let response = query_at(
        &mut server,
        "textDocument/completion",
        text,
        text.find("{}").unwrap() + 1,
    );
    let items = response["result"]["items"].as_array().unwrap();
    for &(name, detail) in wings_sema::operations::BUILTIN_FUNCTION_SIGNATURES {
        let item = items.iter().find(|i| i["label"] == name).unwrap();
        assert_eq!(item["kind"], 3);
        assert_eq!(item["detail"], detail);
    }
    assert_eq!(
        items.iter().filter(|i| i["label"] == "defer_reply").count(),
        1
    );
}
