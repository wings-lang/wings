//! Deterministic regression replay of `fuzz/seeds/lsp` plus adversarial LSP overlay sequences.

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

fn exercise(data: &[u8]) {
    let mut server = wings_lsp::Server::default();
    let _ = server.handle(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "capabilities": {
                "general": { "positionEncodings": ["utf-16"] }
            }
        }
    }));

    if let Ok(value) = serde_json::from_slice::<Value>(data) {
        let _ = server.handle(&value);
    }

    let uri = "untitled:regression.wings";
    let chunks: Vec<String> = data
        .split(|&b| b == 0)
        .take(8)
        .map(|slice| String::from_utf8_lossy(slice).into_owned())
        .collect();
    if let Some((first, rest)) = chunks.split_first() {
        let _ = server.handle(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri,
                    "languageId": "wings",
                    "version": 1,
                    "text": first,
                }
            }
        }));
        for (idx, edit) in rest.iter().enumerate() {
            let _ = server.handle(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": uri, "version": idx as i64 + 2 },
                    "contentChanges": [{ "text": edit }]
                }
            }));
            for (req_id, method) in [
                (10 + idx * 4, "textDocument/documentSymbol"),
                (11 + idx * 4, "textDocument/semanticTokens/full"),
                (12 + idx * 4, "textDocument/formatting"),
                (13 + idx * 4, "textDocument/codeAction"),
            ] {
                let _ = server.handle(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": method,
                    "params": { "textDocument": { "uri": uri } }
                }));
            }
            for (req_id, method) in [
                (100 + idx * 4, "textDocument/hover"),
                (101 + idx * 4, "textDocument/definition"),
                (102 + idx * 4, "textDocument/completion"),
                (103 + idx * 4, "textDocument/signatureHelp"),
            ] {
                let _ = server.handle(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": method,
                    "params": {
                        "textDocument": { "uri": uri },
                        "position": { "line": 0, "character": 5 }
                    }
                }));
            }
        }
        let _ = server.handle(&json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didClose",
            "params": { "textDocument": { "uri": uri } }
        }));
    }
}

#[test]
fn fuzz_seeds_and_adversarial_lsp_overlays_never_panic() {
    let seeds_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/seeds/lsp");
    if let Ok(entries) = fs::read_dir(&seeds_dir) {
        for entry in entries.flatten() {
            if let Ok(bytes) = fs::read(entry.path()) {
                exercise(&bytes);
            }
        }
    }

    let cases: [&[u8]; 6] = [
        b"",
        b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"textDocument/hover\",\"params\":null}",
        b"{\"jsonrpc\":\"2.0\",\"id\":[],\"method\":\"initialize\"}",
        b"actor A { state x = 0\n on f -> int => x }\0actor A { state x = \0actor A { on f -> ",
        b"fn a(x: int) -> int => x\0\xFF\xFE\0",
        b"{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"textDocument/rename\",\"params\":{\"textDocument\":{\"uri\":\"untitled:missing.wings\"},\"position\":{\"line\":999999,\"character\":999999},\"newName\":\"x\"}}",
    ];
    for case in cases {
        exercise(case);
    }
}
