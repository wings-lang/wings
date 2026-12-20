use super::*;
use wings_sema::stdlib::{BUILTINS, Kind, Lowering};

pub(super) fn complete(document: &Document, offset: usize, labels: &mut HashMap<String, Value>) {
    let before = document.source.text()[..offset]
        .trim_end_matches(|character: char| character.is_alphanumeric() || character == '_');
    let receiver = before.trim_end().strip_suffix('.');
    let resolved = document
        .analysis
        .builtins
        .iter()
        .find_map(|(span, entry)| {
            (span.start <= offset && offset <= span.end).then_some(entry.receiver)
        })
        .or_else(|| {
            let prefix = receiver?.trim_end().trim_end_matches('?').trim_end();
            document
                .analysis
                .receiver_kind(prefix.len().checked_sub(1)?)
        });
    for entry in BUILTINS {
        let constructor = matches!(entry.lowering, Lowering::Static(_));
        if receiver.is_some() {
            if constructor || resolved.is_some_and(|kind| kind != entry.receiver) {
                continue;
            }
        } else if !constructor && entry.receiver == Kind::Json {
            continue;
        }
        let label = entry.label();
        let kind = if constructor { 3 } else { 2 };
        let item = labels
            .entry(label.clone())
            .or_insert_with(|| json!({ "label": label, "kind": kind }));
        if receiver.is_some() {
            item["kind"] = json!(kind);
        }
        for (field, value) in [
            ("detail", entry.to_string()),
            ("documentation", entry.summary.to_owned()),
        ] {
            item[field] = match item[field].as_str() {
                Some(previous) => json!(format!("{previous}\n{value}")),
                None => json!(value),
            };
        }
    }
}
