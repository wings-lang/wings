use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{Value, json};
use wings_sema::Symbol;
use wings_sema::module::{EditorIndex, analyze_project_with};
use wings_source::Span;
use wings_syntax::MAX_SOURCE_BYTES;

use super::{Document, Graph, SymbolKind, Workspace, range};

struct Candidate {
    text: String,
    spans: Vec<(Span, Span)>,
}

impl Candidate {
    fn remap(&self, span: Span) -> Span {
        let next = self
            .spans
            .partition_point(|(edit, _)| edit.end <= span.start);
        if let Some((_, token)) = self.spans.get(next).filter(|(edit, _)| *edit == span) {
            return *token;
        }
        let shift = next.checked_sub(1).map_or(0, |prior| {
            let (old, updated) = self.spans[prior];
            updated.end as isize - old.end as isize
        });
        Span::new(
            span.start.saturating_add_signed(shift),
            span.end.saturating_add_signed(shift),
        )
    }
}

pub(super) fn edits(
    workspace: &Workspace,
    graph: &Graph,
    document: &Document,
    index: usize,
    new_name: &str,
) -> Result<Value, &'static str> {
    let symbol = &document.analysis.symbols[index];
    if matches!(
        symbol.kind,
        SymbolKind::Actor
            | SymbolKind::Service
            | SymbolKind::Struct
            | SymbolKind::Enum
            | SymbolKind::EnumVariant
            | SymbolKind::TypeAlias
    ) && !wings_sema::is_pascal_case(new_name)
    {
        return Err("actor, struct, enum and type alias names must use PascalCase");
    }
    if symbol.kind == SymbolKind::Const && !wings_sema::is_upper_snake_case(new_name) {
        return Err("const names must use UPPER_SNAKE_CASE");
    }
    if matches!(
        symbol.kind,
        SymbolKind::Local | SymbolKind::Parameter | SymbolKind::State | SymbolKind::Function
    ) && !wings_sema::is_snake_case(new_name)
    {
        return Err("variable, parameter, state and function names must use snake_case");
    }
    let unqualified = symbol.name.rsplit("::").next().unwrap_or(&symbol.name);
    if unqualified == new_name {
        return Ok(json!({(document.uri.clone()): []}));
    }
    let (target, _) = graph.definition(symbol);
    if graph.project.is_remote(target) {
        return Err("package sources are read-only; use an import alias");
    }
    let affected: Vec<_> = workspace
        .graphs
        .values()
        .filter(|graph| graph.documents.contains_key(target))
        .collect();
    if affected
        .iter()
        .any(|graph| graph.diagnostics.iter().any(|d| d.diagnostic.is_error()))
    {
        return Err("cannot verify rename while the document has errors");
    }
    let mut files = BTreeMap::new();
    for (path, file, span) in workspace.occurrences(target, symbol.span, true) {
        files
            .entry(path)
            .or_insert_with(|| (file, Vec::new()))
            .1
            .push(span);
    }
    let shorthand = format!("{unqualified}: {new_name}");
    let mut candidates = BTreeMap::new();
    let mut changes = serde_json::Map::new();
    for (path, (file, mut replacements)) in files {
        replacements.sort_unstable_by_key(|span| (span.start, span.end));
        replacements.dedup();
        let source = file.source.text();
        let mut text = String::with_capacity(source.len());
        let mut spans = Vec::with_capacity(replacements.len());
        let mut edits = Vec::with_capacity(replacements.len());
        let mut previous = 0;
        for span in replacements {
            let replacement = if file
                .analysis
                .shorthand_spans
                .contains(&(span.start, span.end))
            {
                &shorthand
            } else {
                new_name
            };
            let unchanged = source
                .get(previous..span.start)
                .ok_or("rename edits overlap")?;
            if text.len() + unchanged.len() + replacement.len() > MAX_SOURCE_BYTES {
                return Err("rename would exceed the source size limit");
            }
            text.push_str(unchanged);
            text.push_str(replacement);
            spans.push((span, Span::new(text.len() - new_name.len(), text.len())));
            previous = span.end;
            edits.push(json!({"range":range(&file.source, span), "newText":replacement}));
        }
        let tail = source.get(previous..).ok_or("invalid rename span")?;
        if text.len() + tail.len() > MAX_SOURCE_BYTES {
            return Err("rename would exceed the source size limit");
        }
        text.push_str(tail);
        changes.insert(file.uri.clone(), Value::Array(edits));
        candidates.insert(path, Candidate { text, spans });
    }
    for graph in affected {
        verify(graph, target, symbol, new_name, &candidates)?;
    }
    Ok(Value::Object(changes))
}

fn verify(
    graph: &Graph,
    target: &Path,
    symbol: &Symbol,
    new_name: &str,
    candidates: &BTreeMap<&Path, Candidate>,
) -> Result<(), &'static str> {
    let mut updated = EditorIndex::default();
    let result = analyze_project_with(
        &graph.entry,
        &graph.project,
        |path| {
            if let Some(candidate) = candidates.get(path) {
                return Ok(candidate.text.clone());
            }
            if let Some(source) = graph.project.source(path) {
                return source;
            }
            graph
                .documents
                .get(path)
                .map(|document| document.source.text().to_owned())
                .ok_or_else(|| "module not in original workspace".into())
        },
        Some(&mut updated),
    );
    if !result.is_ok() || updated.paths != graph.paths {
        return Err("rename would introduce a name conflict or other diagnostic");
    }
    let remap = |path: &Path, span: Span| {
        candidates
            .get(path)
            .map_or(span, |candidate| candidate.remap(span))
    };
    for (path, file) in &graph.documents {
        let original = &file.analysis;
        let updated = &updated.files[path];
        if original.symbols.len() != updated.symbols.len()
            || original.references.len() != updated.references.len()
            || !original
                .symbols
                .iter()
                .zip(&updated.symbols)
                .all(|(before, after)| {
                    let (owner, _) = graph.definition(before);
                    let expected = if owner == target && before.span == symbol.span {
                        if before.kind == SymbolKind::EnumVariant {
                            format!(
                                "{}::{new_name}",
                                before.name.split("::").next().unwrap_or_default()
                            )
                        } else {
                            new_name.to_owned()
                        }
                    } else if owner == target
                        && symbol.kind == SymbolKind::Enum
                        && before.kind == SymbolKind::EnumVariant
                        && before.name.split("::").next() == Some(&symbol.name)
                    {
                        format!(
                            "{new_name}::{}",
                            before.name.rsplit("::").next().unwrap_or_default()
                        )
                    } else {
                        before.name.clone()
                    };
                    before.source == after.source
                        && before.kind == after.kind
                        && expected == after.name
                        && remap(owner, before.span) == after.span
                })
            || !original
                .references
                .iter()
                .zip(&updated.references)
                .all(|(before, after)| {
                    before.symbol == after.symbol && remap(path, before.span) == after.span
                })
        {
            return Err("rename would change which declaration a reference resolves to");
        }
    }
    Ok(())
}
