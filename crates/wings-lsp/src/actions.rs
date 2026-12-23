use serde_json::{Value, json};

use crate::range;
use crate::workspace::{Document, Graph};

/// Returns quick fixes for warnings in the open document. The only current
/// action binds an unused `Result` expression statement with `let _ =`.
pub(super) fn code_actions(graph: &Graph, document: &Document) -> Value {
    let Some(path) = graph.paths.get(document.analysis.source.0 as usize) else {
        return Value::Array(Vec::new());
    };
    let actions: Vec<Value> = graph
        .diagnostics
        .iter()
        .filter(|problem| {
            problem.path == *path
                && problem.diagnostic.code == "W002"
                && problem.diagnostic.is_warning()
        })
        .filter_map(|problem| {
            let diagnostic = &problem.diagnostic;
            let start = document.source.position(diagnostic.span.start)?;
            let point = json!({ "line": start.line, "character": start.character });
            Some(json!({
                "title": "Bind unused Result with 'let _ ='",
                "kind": "quickfix",
                "diagnostics": [{
                    "range": range(&document.source, diagnostic.span),
                    "severity": 2,
                    "code": diagnostic.code,
                    "source": "wings",
                    "message": diagnostic.message,
                }],
                "edit": {
                    "changes": {
                        document.uri.clone(): [{
                            "range": { "start": point, "end": point },
                            "newText": "let _ = ",
                        }]
                    }
                },
            }))
        })
        .collect();
    Value::Array(actions)
}
