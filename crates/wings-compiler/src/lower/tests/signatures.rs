use crate::lower::*;
use wings_sema::stdlib::{BUILTINS, Kind};

fn sample(kind: Kind) -> &'static str {
    match kind {
        Kind::Int | Kind::Key | Kind::Value => "number",
        Kind::Duration => "span",
        Kind::Size => "limit",
        Kind::Str => "text",
        Kind::Float => "decimal",
        Kind::Bool => "flag",
        Kind::Json => "doc",
        Kind::Bytes => "buffer",
        Kind::List => "numbers",
        Kind::Accumulator | Kind::Element => "number",
        Kind::Predicate => "|item| item > 0",
        Kind::Transform => "|item| item + 1",
        Kind::Step => "|acc, item| acc + item",
        Kind::MapStep => "|acc, key, value| acc + key + value",
        Kind::Map => "entries",
        Kind::Items(&Kind::Json) => "documents",
        Kind::Items(&Kind::Str) => "words",
        _ => panic!("missing argument fixture for {kind}"),
    }
}

#[test]
fn registered_calls_have_checked_lowerings() {
    for entry in BUILTINS {
        let callee = if entry.result == Kind::Decoded {
            "json::decode::<int>".to_owned()
        } else if entry.is_static {
            entry.label()
        } else {
            format!("{}.{}", sample(entry.receiver), entry.name)
        };
        let arguments = entry
            .parameters
            .iter()
            .copied()
            .map(sample)
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!(
            r#"actor Example {{
            on run {{
                let number = 1
                let span = 500ms
                let limit = 64KiB
                let decimal = 1.0
                let flag = true
                let text = "ok"
                let buffer = b"0123456789"
                let doc = json::object()
                let documents = [doc]
                let words = [text]
                let entries: map<int, int> = #{{1: 2}}
                let numbers = [number]
                let result = {callee}({arguments})
            }}
        }}"#
        );
        let analysis = wings_sema::analyze(&source);
        assert!(
            analysis.diagnostics.is_empty(),
            "{entry}: {:?}",
            analysis.diagnostics
        );
        let offset = source.rfind(entry.name).unwrap();
        assert!(
            analysis.builtin_calls.iter().any(|((_, span), resolved)| {
                span.contains(offset) && resolved.lowering == entry.lowering
            }),
            "unresolved hover for {entry}"
        );
        lower(&analysis)
            .and_then(|program| program.validate())
            .unwrap_or_else(|error| panic!("{entry}: {error}"));
    }
}
