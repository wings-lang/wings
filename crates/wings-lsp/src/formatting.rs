use serde_json::{Value, json};

use crate::workspace::Document;

/// Returns a single full-document edit when formatting changes the open
/// document, an empty edit list when it is already formatted, and `null`
/// when the source cannot be parsed.
pub(super) fn format_document(document: &Document) -> Value {
    let text = document.source.text();
    wings_syntax::format::format_source(text)
        .ok()
        .map_or(Value::Null, |formatted| {
            if formatted == text {
                return Value::Array(Vec::new());
            }
            let end = document.source.position(text.len()).unwrap_or_default();
            json!([{
                "range": {
                    "start": { "line": 0, "character": 0 },
                    "end": { "line": end.line, "character": end.character }
                },
                "newText": formatted
            }])
        })
}
