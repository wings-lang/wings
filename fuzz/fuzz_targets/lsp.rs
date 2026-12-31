#![no_main]

use libfuzzer_sys::fuzz_target;
use serde_json::{Value, json};

const MAX_FUZZ_BYTES: usize = 64 * 1024;

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_FUZZ_BYTES {
        return;
    }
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

    // 1. Feed arbitrary JSON-RPC messages directly when the input parses as JSON.
    if let Ok(value) = serde_json::from_slice::<Value>(data) {
        let _ = server.handle(&value);
    }

    // 2. Drive a multi-edit unsaved-overlay session over fragmented Wings source.
    let uri = "untitled:fuzz.wings";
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
        let mut version = 2i64;
        for (idx, edit) in rest.iter().enumerate() {
            let _ = server.handle(&json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didChange",
                "params": {
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": edit }]
                }
            }));
            version += 1;

            let line = (data.get(idx).copied().unwrap_or(0) % 16) as u32;
            let character = (data.get(idx + 1).copied().unwrap_or(0) % 32) as u32;
            for (req_id, method) in [
                (10 + idx * 8, "textDocument/documentSymbol"),
                (11 + idx * 8, "textDocument/semanticTokens/full"),
                (12 + idx * 8, "textDocument/formatting"),
                (13 + idx * 8, "textDocument/codeAction"),
            ] {
                let _ = server.handle(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": method,
                    "params": { "textDocument": { "uri": uri } }
                }));
            }
            for (req_id, method) in [
                (14 + idx * 8, "textDocument/hover"),
                (15 + idx * 8, "textDocument/definition"),
                (16 + idx * 8, "textDocument/completion"),
                (17 + idx * 8, "textDocument/signatureHelp"),
            ] {
                let _ = server.handle(&json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "method": method,
                    "params": {
                        "textDocument": { "uri": uri },
                        "position": { "line": line, "character": character }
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
});
