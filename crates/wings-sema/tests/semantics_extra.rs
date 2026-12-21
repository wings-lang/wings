use wings_sema::{Analysis, SymbolKind, Type, analyze};

mod lifecycle;

fn checked(text: &str) -> Analysis {
    let analysis = analyze(text);
    assert!(
        analysis.diagnostics.is_empty(),
        "{:?}",
        analysis.diagnostics
    );
    analysis
}

fn handler(body: &str) -> String {
    format!("actor P {{ state count = 0; on get(value: int) -> int {{ {body} }} }}")
}

fn assert_error(text: &str, code: &str, fragment: &str) {
    let analysis = analyze(text);
    let diagnostic = analysis
        .diagnostics
        .iter()
        .find(|d| d.code == code && d.message.contains(fragment));
    assert!(
        diagnostic.is_some(),
        "expected {code} containing {fragment:?}, got {:?}",
        analysis.diagnostics
    );
    for diagnostic in &analysis.diagnostics {
        assert!(
            text.get(diagnostic.span.start..diagnostic.span.end)
                .is_some(),
            "{diagnostic:?}"
        );
    }
}

fn assert_clean(text: &str) {
    let analysis = analyze(text);
    assert!(
        analysis.diagnostics.is_empty(),
        "unexpected diagnostics for {text}: {:?}",
        analysis.diagnostics
    );
}

#[path = "semantics_extra/bindings.rs"]
mod bindings;
#[path = "semantics_extra/capabilities.rs"]
mod capabilities;
#[path = "semantics_extra/expressions.rs"]
mod expressions;
#[path = "semantics_extra/functions.rs"]
mod functions;
#[path = "semantics_extra/limits_and_types.rs"]
mod limits_and_types;
#[path = "semantics_extra/messaging.rs"]
mod messaging;
#[path = "semantics_extra/resolution.rs"]
mod resolution;
#[path = "semantics_extra/values.rs"]
mod values;
