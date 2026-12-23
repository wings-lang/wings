mod builtins;
mod formatting;
mod rename;
mod transport;
mod uri;
mod workspace;

use std::collections::HashMap;
use std::io::{self, BufRead, Write};

use serde_json::{Value, json};
use wings_sema::{SymbolKind, module::ModuleSymbols};
use wings_source::{Position, SourceFile, Span};
use workspace::{Buffer, Document, Graph, Workspace};

#[derive(Default)]
pub struct Server {
    initialized: bool,
    shutdown: bool,
    workspace: Workspace,
}

impl Server {
    pub fn handle(&mut self, message: &Value) -> Vec<Value> {
        if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || !message.is_object()
            || message
                .get("id")
                .is_some_and(|id| !id.is_null() && !id.is_string() && !id.is_number())
        {
            return vec![error(&Value::Null, -32600, "invalid JSON-RPC request")];
        }
        let id = message.get("id");
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            if message.get("method").is_none()
                && (message.get("result").is_some() || message.get("error").is_some())
            {
                return Vec::new();
            }
            return id
                .map(|id| vec![error(id, -32600, "invalid JSON-RPC request")])
                .unwrap_or_default();
        };
        let params = &message["params"];
        if method == "initialize" && !self.initialized && !self.shutdown {
            let Some(id) = id else {
                return Vec::new();
            };
            if let Some(encodings) = params
                .pointer("/capabilities/general/positionEncodings")
                .and_then(Value::as_array)
                && !encodings.iter().any(|encoding| encoding == "utf-16")
            {
                return vec![error(
                    id,
                    -32602,
                    "this prototype requires UTF-16 positions",
                )];
            }
            self.initialized = true;
            return vec![response(
                id,
                json!({
                    "capabilities": {
                        "positionEncoding": "utf-16",
                        "textDocumentSync": { "openClose": true, "change": 1, "save": true },
                        "hoverProvider": true,
                        "definitionProvider": true,
                        "referencesProvider": true,
                        "documentSymbolProvider": true,
                        "documentFormattingProvider": true,
                        "renameProvider": { "prepareProvider": true },
                        "completionProvider": { "resolveProvider": false }
                    },
                    "serverInfo": { "name": "wings-lsp", "version": env!("CARGO_PKG_VERSION") }
                }),
            )];
        }
        if !self.initialized {
            return id
                .map(|id| vec![error(id, -32002, "server not initialized")])
                .unwrap_or_default();
        }
        if method == "shutdown" && !self.shutdown {
            if let Some(id) = id {
                self.shutdown = true;
                return vec![response(id, Value::Null)];
            }
            return Vec::new();
        }
        if self.shutdown {
            return id
                .map(|id| vec![error(id, -32600, "server has shut down")])
                .unwrap_or_default();
        }
        match method {
            "wings/packageSource" => {
                let Some(id) = id else {
                    return Vec::new();
                };
                let text = params
                    .get("uri")
                    .and_then(Value::as_str)
                    .filter(|uri| uri.starts_with("wings-pkg:"))
                    .and_then(|uri| self.workspace.get(uri))
                    .map(|(_, document)| document.source.text());
                vec![response(id, json!(text))]
            }
            "textDocument/didOpen" | "textDocument/didChange" => self.update(method, params),
            "textDocument/didSave" | "workspace/didChangeWatchedFiles" => {
                self.workspace.refresh(None)
            }
            "textDocument/didClose" => {
                if let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) {
                    let path = uri::path(uri);
                    if self
                        .workspace
                        .buffers
                        .get(&path)
                        .is_some_and(|buffer| buffer.uri == uri)
                    {
                        self.workspace.buffers.remove(&path);
                    }
                    self.workspace.refresh(Some(uri))
                } else {
                    Vec::new()
                }
            }
            "initialized" | "$/cancelRequest" | "$/setTrace" => Vec::new(),
            "textDocument/formatting" => {
                let Some(id) = id else {
                    return Vec::new();
                };
                let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
                    return vec![error(id, -32602, "expected textDocument.uri")];
                };
                let Some((_, document)) = self.workspace.get(uri) else {
                    return vec![error(id, -32602, "expected an open document")];
                };
                vec![response(id, formatting::format_document(document))]
            }
            "textDocument/documentSymbol" => {
                let Some(id) = id else {
                    return Vec::new();
                };
                let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
                    return vec![error(id, -32602, "expected textDocument.uri")];
                };
                let Some((_, document)) = self.workspace.get(uri) else {
                    return vec![error(id, -32602, "expected an open document")];
                };
                let symbols: Vec<Value> = document
                    .analysis
                    .symbols
                    .iter()
                    .filter(|symbol| symbol.source == document.analysis.source)
                    .filter(|symbol| {
                        matches!(
                            symbol.kind,
                            SymbolKind::Actor
                                | SymbolKind::Struct
                                | SymbolKind::Enum
                                | SymbolKind::TypeAlias
                                | SymbolKind::Const
                                | SymbolKind::Handler
                                | SymbolKind::Function
                                | SymbolKind::State
                        )
                    })
                    .map(|symbol| {
                        let lsp_kind = match symbol.kind {
                            SymbolKind::Actor => 5,        // Class
                            SymbolKind::Struct => 23,      // Struct
                            SymbolKind::Enum => 10,        // Enum
                            SymbolKind::EnumVariant => 22, // EnumMember
                            SymbolKind::TypeAlias => 26,   // TypeParameter
                            SymbolKind::Const => 14,       // Constant
                            SymbolKind::Handler => 6,      // Method
                            SymbolKind::Function => 12,    // Function
                            SymbolKind::State => 8,        // Field
                            _ => 13,                       // Variable
                        };
                        let sym_range = range(&document.source, symbol.span);
                        json!({
                            "name": symbol.name,
                            "detail": document.analysis.type_detail(symbol),
                            "kind": lsp_kind,
                            "range": sym_range,
                            "selectionRange": sym_range,
                        })
                    })
                    .collect();
                vec![response(id, Value::Array(symbols))]
            }
            "textDocument/hover"
            | "textDocument/definition"
            | "textDocument/references"
            | "textDocument/prepareRename"
            | "textDocument/rename"
            | "textDocument/completion" => {
                let Some(id) = id else {
                    return Vec::new();
                };
                let Some((graph, document, offset)) = self.query(params) else {
                    return vec![error(
                        id,
                        -32602,
                        "expected an open document and valid UTF-16 position",
                    )];
                };
                let result = match method {
                    "textDocument/hover" => {
                        let detail = document
                            .analysis
                            .builtins
                            .iter()
                            .find(|(span, _)| span.contains(offset))
                            .map(|(_, entry)| format!("{entry}\n{}", entry.summary))
                            .or_else(|| {
                                document.analysis.symbol_at(offset).map(|symbol| {
                                    format!(
                                        "{}: {}",
                                        symbol.name,
                                        document.analysis.type_detail(symbol)
                                    )
                                })
                            })
                            .or_else(|| hover_error_operator(document.source.text(), offset));
                        detail.map_or(Value::Null, |value| {
                            json!({
                                "contents": { "kind": "plaintext", "value": value }
                            })
                        })
                    }
                    "textDocument/definition" => document.analysis.symbol_at(offset).map_or(
                        Value::Null,
                        |symbol| {
                            let (_, target) = graph.definition(symbol);
                            json!({"uri": target.uri, "range": range(&target.source, symbol.span)})
                        },
                    ),
                    "textDocument/references" => {
                        let include_decl = params
                            .pointer("/context/includeDeclaration")
                            .and_then(Value::as_bool)
                            .unwrap_or(true);
                        let target_index = find_symbol_index(&document.analysis, offset);
                        match target_index {
                            Some(sym_idx) => {
                                let symbol = &document.analysis.symbols[sym_idx];
                                let (path, _) = graph.definition(symbol);
                                Value::Array(
                                    self.workspace
                                        .occurrences(path, symbol.span, include_decl)
                                        .into_iter()
                                        .map(|(_, file, span)| {
                                            json!({
                                                "uri": file.uri, "range": range(&file.source, span)
                                            })
                                        })
                                        .collect(),
                                )
                            }
                            None => Value::Array(Vec::new()),
                        }
                    }
                    "textDocument/prepareRename" => find_symbol_index(&document.analysis, offset)
                        .and_then(|sym_idx| {
                            let symbol = document.analysis.symbols.get(sym_idx)?;
                            if graph.project.is_remote(graph.definition(symbol).0) {
                                return None;
                            }
                            let hit_span = document
                                .analysis
                                .references
                                .iter()
                                .find(|r| {
                                    r.symbol == sym_idx
                                        && (r.span.contains(offset)
                                            || (r.span.start < r.span.end && r.span.end == offset))
                                })
                                .map_or(symbol.span, |r| r.span);
                            Some(json!({
                                "range": range(&document.source, hit_span),
                                "placeholder": symbol.name,
                            }))
                        })
                        .unwrap_or(Value::Null),
                    "textDocument/rename" => {
                        let Some(new_name) = params.get("newName").and_then(Value::as_str) else {
                            return vec![error(id, -32602, "expected newName string")];
                        };
                        if new_name == "_" || !wings_syntax::is_valid_identifier(new_name) {
                            return vec![error(
                                id,
                                -32602,
                                "newName must be a valid non-reserved identifier",
                            )];
                        }
                        match find_symbol_index(&document.analysis, offset) {
                            Some(index) => match rename::edits(
                                &self.workspace,
                                graph,
                                document,
                                index,
                                new_name,
                            ) {
                                Ok(changes) => json!({ "changes": changes }),
                                Err(reason) => return vec![error(id, -32602, reason)],
                            },
                            None => Value::Null,
                        }
                    }
                    _ => {
                        let mut labels: HashMap<String, Value> = HashMap::new();
                        for (name, detail) in [
                            ("monitor", "pid.monitor(handler) -> ()"),
                            ("stop", "self.stop() -> ()"),
                            ("tell", "pid.tell(msg) -> ()"),
                            ("send_after", "pid.send_after(duration, msg) -> ()"),
                            (
                                "ask",
                                "pid.ask(msg, timeout: duration, then: handler) -> req",
                            ),
                            ("cancel", "req.cancel() -> ()"),
                        ] {
                            labels.insert(
                                name.to_owned(),
                                json!({ "label": name, "kind": 2, "detail": detail }),
                            );
                        }
                        for &(keyword, _) in wings_syntax::KEYWORDS {
                            labels.insert(
                                keyword.to_owned(),
                                json!({ "label": keyword, "kind": 14 }),
                            );
                        }
                        for keyword in [wings_syntax::SUPERVISOR_MODIFIER, "protocol", "capture"] {
                            labels.insert(
                                keyword.to_owned(),
                                json!({ "label": keyword, "kind": 14 }),
                            );
                        }
                        for ty in wings_sema::BUILTIN_TYPES
                            .iter()
                            .map(|(name, _)| *name)
                            .chain(["[int]", "map<int, int>", "Result<int, str>"])
                        {
                            labels.insert(ty.to_owned(), json!({ "label": ty, "kind": 7 }));
                        }
                        for (name, detail) in [
                            ("gc", "() -> ()"),
                            ("fail", "([str]) -> !"),
                            ("spawn", "Actor() -> pid<Actor>"),
                            ("hostcall", "(str, bytes, int) -> bytes"),
                            (
                                "hostcall_async",
                                "(str, bytes, int, then: handler(ctx...)) -> req",
                            ),
                        ] {
                            labels.insert(
                                name.to_owned(),
                                json!({ "label": name, "kind": 3, "detail": detail }),
                            );
                        }
                        builtins::complete(document, offset, &mut labels);
                        for symbol in document.analysis.visible_symbols(offset) {
                            if symbol.name.starts_with('$') || symbol.name.contains("$g") {
                                continue;
                            }
                            let kind = match symbol.kind {
                                SymbolKind::Actor
                                | SymbolKind::Struct
                                | SymbolKind::Enum
                                | SymbolKind::TypeAlias => 7,
                                SymbolKind::Const => 21,
                                SymbolKind::EnumVariant => 20,
                                SymbolKind::Handler | SymbolKind::Function => 3,
                                _ => 6,
                            };
                            labels.insert(
                                symbol.name.clone(),
                                json!({ "label": symbol.name, "kind": kind, "detail": document.analysis.type_detail(symbol) }),
                            );
                        }
                        if expects_reply_modifier(&document.source.text()[..offset]) {
                            for label in [wings_syntax::REPLY_MODIFIER, wings_syntax::DOWN_MODIFIER]
                            {
                                labels.insert(
                                    label.to_owned(),
                                    json!({ "label": label, "kind": 14 }),
                                );
                            }
                        }
                        let mut items: Vec<Value> = labels.into_values().collect();
                        items.sort_by(|left, right| {
                            left["label"].as_str().cmp(&right["label"].as_str())
                        });
                        json!({ "isIncomplete": false, "items": items })
                    }
                };
                vec![response(id, result)]
            }
            _ => id
                .map(|id| vec![error(id, -32601, "method not found")])
                .unwrap_or_default(),
        }
    }

    fn update(&mut self, method: &str, params: &Value) -> Vec<Value> {
        let Some(uri) = params.pointer("/textDocument/uri").and_then(Value::as_str) else {
            return Vec::new();
        };
        if uri.starts_with("wings-pkg:") {
            return Vec::new();
        }
        let Some(version) = params
            .pointer("/textDocument/version")
            .and_then(Value::as_i64)
        else {
            return Vec::new();
        };
        let path = uri::path(uri);
        let previous = self.workspace.buffers.get(&path);
        if previous.is_some_and(|buffer| buffer.version >= version || buffer.uri != uri) {
            return Vec::new();
        }
        let text = if method == "textDocument/didOpen" {
            params.pointer("/textDocument/text").and_then(Value::as_str)
        } else {
            if previous.is_none() {
                return Vec::new();
            }
            let Some(changes) = params["contentChanges"].as_array() else {
                return Vec::new();
            };
            if changes.iter().any(|change| change.get("range").is_some()) {
                return Vec::new();
            }
            changes.last().and_then(|change| change["text"].as_str())
        };
        let Some(text) = text else {
            return Vec::new();
        };
        self.workspace.buffers.insert(
            path,
            Buffer {
                uri: uri.to_owned(),
                version,
                text: text.to_owned(),
            },
        );
        self.workspace.refresh(Some(uri))
    }

    fn query(&self, params: &Value) -> Option<(&Graph, &Document, usize)> {
        let uri = params.pointer("/textDocument/uri")?.as_str()?;
        let (graph, document) = self.workspace.get(uri)?;
        let position = Position {
            line: u32::try_from(params.pointer("/position/line")?.as_u64()?).ok()?,
            character: u32::try_from(params.pointer("/position/character")?.as_u64()?).ok()?,
        };
        Some((graph, document, document.source.offset(position)?))
    }
}

fn range(source: &SourceFile, span: Span) -> Value {
    let start = source.position(span.start).unwrap_or_default();
    let end = source.position(span.end.max(span.start)).unwrap_or(start);
    json!({ "start": { "line": start.line, "character": start.character }, "end": { "line": end.line, "character": end.character } })
}

fn response(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn hover_error_operator(text: &str, offset: usize) -> Option<String> {
    use wings_syntax::TokenKind;
    let (tokens, _) = wings_syntax::lex(text);
    let non_trivia: Vec<_> = tokens.iter().filter(|tok| !tok.kind.is_trivia()).collect();
    let idx = non_trivia
        .iter()
        .position(|tok| tok.span.contains(offset))?;
    let tok = non_trivia[idx];
    match tok.kind {
        TokenKind::Question => {
            let next_is_dot = non_trivia
                .get(idx + 1)
                .is_some_and(|next| next.kind == TokenKind::Dot);
            if next_is_dot {
                return None;
            }
            Some(
                "? (error propagation): unwraps T? or Result<T, E>; on null/Err it returns normally and commits candidate actor state (unlike fail(), which faults and rolls back state). Already-dispatched effects remain."
                    .to_string(),
            )
        }
        TokenKind::Identifier if &text[tok.span.start..tok.span.end] == "fail" => Some(
            "fail([str]) -> !: raises a managed actor fault and rolls back uncommitted candidate state (unlike ?, which returns normally and commits state). Already-dispatched effects are not undone."
                .to_string(),
        ),
        _ => None,
    }
}

fn expects_reply_modifier(prefix: &str) -> bool {
    use wings_syntax::{REPLY_MODIFIER, TokenKind};

    let word = prefix
        .rsplit(|ch: char| ch != '_' && !ch.is_alphanumeric())
        .next()
        .unwrap_or("");
    if !REPLY_MODIFIER.starts_with(word) {
        return false;
    }
    let (tokens, _) = wings_syntax::lex(prefix);
    let mut tokens = tokens
        .iter()
        .rev()
        .skip(1)
        .skip_while(|token| token.kind == TokenKind::Whitespace);
    if !word.is_empty()
        && !tokens
            .next()
            .is_some_and(|token| token.kind == TokenKind::Identifier)
    {
        return false;
    }
    tokens
        .find(|token| !token.kind.is_trivia())
        .is_some_and(|token| token.kind == TokenKind::On)
}

fn find_reference_at(analysis: &ModuleSymbols, offset: usize) -> Option<usize> {
    let idx = analysis
        .references
        .partition_point(|reference| reference.span.start <= offset);
    for reference in analysis.references[..idx].iter().rev() {
        if reference.span.contains(offset) {
            return Some(reference.symbol);
        }
        if reference.span.end < offset {
            break;
        }
    }
    None
}

fn find_reference_ending_at(analysis: &ModuleSymbols, offset: usize) -> Option<usize> {
    let idx = analysis
        .references
        .partition_point(|reference| reference.span.start < offset);
    for reference in analysis.references[..idx].iter().rev() {
        if reference.span.end == offset {
            return Some(reference.symbol);
        }
        if reference.span.end < offset {
            break;
        }
    }
    None
}

fn find_symbol_index(analysis: &ModuleSymbols, offset: usize) -> Option<usize> {
    find_reference_at(analysis, offset)
        .or_else(|| {
            analysis
                .symbols
                .iter()
                .position(|symbol| symbol.source == analysis.source && symbol.span.contains(offset))
        })
        .or_else(|| find_reference_ending_at(analysis, offset))
        .or_else(|| {
            analysis.symbols.iter().position(|symbol| {
                symbol.source == analysis.source
                    && symbol.span.start < symbol.span.end
                    && symbol.span.end == offset
            })
        })
}

pub fn run(mut reader: impl BufRead, mut writer: impl Write) -> io::Result<bool> {
    let mut server = Server::default();
    while let Some(message) = transport::read_message(&mut reader)? {
        if message["method"] == "exit" {
            return Ok(server.shutdown);
        }
        for response in server.handle(&message) {
            transport::write_message(&mut writer, &response)?;
        }
    }
    Ok(false)
}
