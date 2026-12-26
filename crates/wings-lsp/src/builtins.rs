use super::*;
use wings_sema::stdlib::{BUILTINS, Kind};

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
    for operation in operations(document, before) {
        let item = labels
            .entry(operation.name.to_owned())
            .or_insert_with(|| json!({ "label": operation.name, "kind": 2 }));
        item["detail"] = match item["detail"].as_str() {
            Some(previous) => json!(format!("{previous}\n{operation}")),
            None => json!(operation.to_string()),
        };
    }
    if receiver.is_none() {
        labels.insert(
            "defer_reply".into(),
            json!({"label":"defer_reply", "kind":3,"detail": wings_sema::operations::DEFER_REPLY}),
        );
    }
    for entry in BUILTINS {
        let constructor = entry.is_static;
        if receiver.is_some() {
            if constructor || resolved.is_some_and(|kind| !kind.matches_receiver(entry.receiver)) {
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

fn operations(
    document: &Document,
    before: &str,
) -> impl Iterator<Item = &'static wings_sema::operations::Operation> {
    use wings_sema::Type;
    let receiver = before.trim_end().strip_suffix('.').map(str::trim_end);
    let kind = receiver.and_then(|prefix| {
        if prefix
            .split(|ch: char| !ch.is_alphanumeric() && ch != '_')
            .next_back()
            == Some("self")
        {
            return Some("self");
        }
        Some(
            match &document
                .analysis
                .symbol_at(prefix.len().checked_sub(1)?)?
                .ty
            {
                Type::ActorPid(_) => "pid",
                Type::Pid => "bare",
                Type::Timer => "timer",
                Type::Monitor => "mon",
                Type::RequestId => "req",
                Type::ReplyTo(_) => "ReplyTo<T>",
                Type::Unknown => return None,
                _ => "other",
            },
        )
    });
    wings_sema::operations::OPERATIONS
        .iter()
        .filter(move |entry| match kind {
            Some("bare") => entry.name == "monitor",
            Some("self") => matches!(entry.receiver, "pid" | "self"),
            Some(expected) => entry.receiver == expected,
            None => entry.name != "reply",
        })
}

pub(super) fn operation_hover(document: &Document, offset: usize) -> Option<String> {
    let text = document.source.text();
    let word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let before = text[..offset].trim_end_matches(word);
    let rest = text[offset..].trim_start_matches(word);
    if !rest.trim_start().starts_with('(') {
        return None;
    }
    let name = &text[before.len()..text.len() - rest.len()];
    if !before.trim_end().ends_with('.') {
        return (name == "defer_reply").then(|| wings_sema::operations::DEFER_REPLY.to_owned());
    }
    let matches = operations(document, before)
        .filter(|item| item.name == name)
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    (!matches.is_empty()).then(|| matches.join("\n"))
}
