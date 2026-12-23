mod support;

use serde_json::json;
use support::{URI, open, request, server};

#[test]
fn semantic_tokens_encode_utf16_deltas_and_symbol_kinds() {
    let mut srv = server();
    let text = "// note \u{1F600}\nconst LIMIT = 2\nactor P {\n  state n = 0\n  pub on add(x: int) -> int {\n    let y = \"\u{00E9}\u{1F600}\"\n    y.len() + x + LIMIT\n  }\n}\n";
    open(&mut srv, URI, 1, text);
    let response = srv.handle(&request(
        json!(1),
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": URI } }),
    ));
    let data: Vec<u64> = response[0]["result"]["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_u64().unwrap())
        .collect();
    assert_eq!(data.len() % 5, 0);
    let mut line = 0u64;
    let mut character = 0u64;
    let mut tokens = Vec::new();
    for chunk in data.as_chunks::<5>().0 {
        if chunk[0] == 0 {
            character += chunk[1];
        } else {
            line += chunk[0];
            character = chunk[1];
        }
        tokens.push((line, character, chunk[2], chunk[3], chunk[4]));
    }
    let expected = [
        (0, 0, 10, 13, 0), // comment with emoji (UTF-16 length 10)
        (1, 0, 5, 10, 0),  // const
        (1, 6, 5, 8, 1),   // LIMIT (const, readonly)
        (1, 14, 1, 12, 0), // 2
        (2, 0, 5, 10, 0),  // actor
        (2, 6, 1, 1, 0),   // P (class)
        (3, 2, 5, 10, 0),  // state
        (3, 8, 1, 7, 0),   // n (property)
        (4, 2, 3, 10, 0),  // pub
        (4, 6, 2, 10, 0),  // on
        (4, 9, 3, 6, 0),   // add (method)
        (4, 13, 1, 9, 0),  // x (parameter)
        (4, 16, 3, 0, 0),  // int (builtin type)
        (5, 4, 3, 10, 0),  // let
        (5, 8, 1, 8, 0),   // y (variable)
        (5, 12, 5, 11, 0), // "é😀" (UTF-16 length 5)
    ];
    for token in expected {
        assert!(
            tokens.contains(&token),
            "missing token {token:?}: {tokens:?}"
        );
    }
    for token in [(6, 4, 1, 8, 0), (6, 14, 1, 9, 0), (6, 18, 5, 8, 1)] {
        assert!(
            tokens.contains(&token),
            "missing reference {token:?}: {tokens:?}"
        );
    }
}
