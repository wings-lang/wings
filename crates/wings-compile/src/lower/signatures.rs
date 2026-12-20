use super::*;
use wings_sema::stdlib::{BUILTINS, Kind, Lowering};

fn sample(kind: Kind) -> &'static str {
    match kind {
        Kind::Int | Kind::Key | Kind::Value => "number",
        Kind::Str => "text",
        Kind::Float => "decimal",
        Kind::Bool => "flag",
        Kind::Json => "doc",
        Kind::Bytes => "buffer",
        Kind::List => "numbers",
        Kind::Map => "entries",
        Kind::Items(&Kind::Json) => "documents",
        _ => panic!("missing argument fixture for {kind}"),
    }
}

#[test]
fn registered_calls_have_checked_lowerings() {
    for entry in BUILTINS {
        let callee = match entry.lowering {
            Lowering::Static(_) => entry.label(),
            _ => format!("{}.{}", sample(entry.receiver), entry.name),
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
                let decimal = 1.0
                let flag = true
                let text = "ok"
                let buffer = b"0123456789"
                let doc = json::object()
                let documents = [doc]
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
