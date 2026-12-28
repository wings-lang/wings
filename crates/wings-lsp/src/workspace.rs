use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use wings_project::{Project, read_source_bounded};
use wings_sema::module::{EditorIndex, ModuleSymbols, analyze_project_with};
use wings_sema::{ModuleDiagnostic, Symbol};
use wings_source::{Diagnostic, SourceFile, Span};

use super::{range, uri};

pub(super) struct Buffer {
    pub uri: String,
    pub version: i64,
    pub text: String,
}

pub(super) struct Document {
    pub source: SourceFile,
    pub analysis: ModuleSymbols,
    pub uri: String,
}

pub(super) struct Graph {
    pub entry: PathBuf,
    pub project: Project,
    pub paths: Vec<PathBuf>,
    pub documents: BTreeMap<PathBuf, Document>,
    pub diagnostics: Vec<ModuleDiagnostic>,
    watched: HashSet<PathBuf>,
}

impl Graph {
    pub fn new(entry: &Path, project: Project, buffers: &BTreeMap<PathBuf, Buffer>) -> Self {
        let mut index = EditorIndex::default();
        let mut watched = HashSet::new();
        let mut result = analyze_project_with(
            entry,
            &project,
            |path| {
                if let Some(source) = project.source(path) {
                    return source;
                }
                watched.insert(path.to_owned());
                if path != entry && !entry.is_absolute() {
                    return Err("imports require a local file URI".into());
                }
                if let Some(buffer) = buffers.get(path) {
                    return Ok(buffer.text.clone());
                }
                if !entry.is_absolute()
                    || path
                        .extension()
                        .is_none_or(|extension| extension != "wings")
                {
                    return Err("expected a local .wings module".into());
                }
                read_source_bounded(path)
            },
            Some(&mut index),
        );
        let documents = index
            .files
            .into_iter()
            .map(|(path, analysis)| {
                let uri = if project.is_remote(&path) {
                    uri::file_uri(&path).replacen("file:", "wings-pkg:", 1)
                } else {
                    buffers
                        .get(&path)
                        .map_or_else(|| uri::file_uri(&path), |buffer| buffer.uri.clone())
                };
                let source = SourceFile::new(
                    analysis.source,
                    result.sources.remove(&path).unwrap_or_default(),
                );
                (
                    path,
                    Document {
                        source,
                        analysis,
                        uri,
                    },
                )
            })
            .collect();
        Self {
            entry: entry.to_owned(),
            project,
            paths: index.paths,
            documents,
            diagnostics: result.diagnostics,
            watched,
        }
    }

    pub fn definition(&self, symbol: &Symbol) -> (&Path, &Document) {
        let path = &self.paths[symbol.source.0 as usize];
        (path, &self.documents[path])
    }
}

#[derive(Default)]
pub(super) struct Workspace {
    pub buffers: BTreeMap<PathBuf, Buffer>,
    pub graphs: BTreeMap<PathBuf, Graph>,
    published: BTreeMap<String, Vec<Value>>,
}

impl Workspace {
    pub fn get(&self, uri: &str) -> Option<(&Graph, &Document)> {
        if uri.starts_with("wings-pkg:") {
            return self.graphs.values().find_map(|graph| {
                graph
                    .documents
                    .values()
                    .find(|document| document.uri == uri)
                    .map(|document| (graph, document))
            });
        }
        let path = uri::path(uri);
        if self.buffers.get(&path)?.uri != uri {
            return None;
        }
        self.graphs
            .get(&path)
            .or_else(|| {
                self.graphs
                    .values()
                    .find(|graph| graph.documents.contains_key(&path))
            })
            .and_then(|graph| Some((graph, graph.documents.get(&path)?)))
    }

    pub fn refresh(&mut self, changed: Option<&str>) -> Vec<Value> {
        let dirty = changed.map(uri::path);
        self.graphs.retain(|_, graph| {
            dirty
                .as_ref()
                .is_some_and(|path| !graph.watched.contains(path))
        });
        let mut active = HashSet::new();
        let mut next = BTreeMap::<String, Vec<Value>>::new();
        for path in self.buffers.keys() {
            let config = if path.is_absolute() {
                Project::discover(path)
            } else {
                Ok(Project::default())
            };
            let project = config.as_ref().cloned().unwrap_or_default();
            let entry = project.entry.as_deref().unwrap_or(path);
            for root in [entry, path] {
                active.insert(root.to_owned());
                if self
                    .graphs
                    .get(root)
                    .is_some_and(|graph| graph.project != project)
                {
                    self.graphs.remove(root);
                }
                let graph = self
                    .graphs
                    .entry(root.to_owned())
                    .or_insert_with(|| Graph::new(root, project.clone(), &self.buffers));
                if let Some(document) = graph.documents.get(path) {
                    if let Err(error) = &config {
                        add_diagnostic(
                            &mut next,
                            document,
                            &Diagnostic::error("M010", error, Span::default()),
                        );
                    }
                    break;
                }
                if root == path {
                    break;
                }
            }
        }
        self.graphs.retain(|entry, _| active.contains(entry));
        for graph in self.graphs.values() {
            for problem in &graph.diagnostics {
                if let Some(document) = graph.documents.get(&problem.path) {
                    add_diagnostic(&mut next, document, &problem.diagnostic);
                } else if problem.path == graph.entry {
                    let uri = self
                        .buffers
                        .get(&graph.entry)
                        .map_or_else(|| uri::file_uri(&graph.entry), |buffer| buffer.uri.clone());
                    let severity = if problem.diagnostic.is_warning() {
                        2
                    } else {
                        1
                    };
                    next.entry(uri).or_default().push(json!({
                        "range": range(&SourceFile::new(wings_source::SourceId(0), ""), Span::default()),
                        "severity": severity, "code": problem.diagnostic.code, "source": "wings", "message": problem.diagnostic.message
                    }));
                }
            }
        }
        let mut messages = Vec::new();
        let updates: BTreeSet<_> = next
            .keys()
            .chain(self.published.keys())
            .map(String::as_str)
            .filter(|uri| Some(*uri) != changed && self.published.get(*uri) != next.get(*uri))
            .collect();
        for uri in changed.into_iter().chain(updates) {
            let mut params = json!({"uri":uri, "diagnostics":next.get(uri).map(Vec::as_slice).unwrap_or_default()});
            if let Some(buffer) = self
                .buffers
                .get(&uri::path(uri))
                .filter(|buffer| buffer.uri == uri)
            {
                params["version"] = json!(buffer.version);
            }
            messages.push(json!({"jsonrpc":"2.0", "method":"textDocument/publishDiagnostics", "params":params}));
        }
        self.published = next;
        messages
    }

    pub fn occurrences(
        &self,
        target: &Path,
        span: Span,
        include_declaration: bool,
    ) -> Vec<(&Path, &Document, Span)> {
        let mut seen = HashSet::new();
        let mut locations = Vec::new();
        for graph in self.graphs.values() {
            let Some((target_path, declaration)) = graph.documents.get_key_value(target) else {
                continue;
            };
            if include_declaration && locations.is_empty() {
                locations.push((target_path.as_path(), declaration, span));
            }
            for (path, document) in &graph.documents {
                for reference in &document.analysis.references {
                    let symbol = &document.analysis.symbols[reference.symbol];
                    if symbol.source == declaration.source.id
                        && symbol.span == span
                        && seen.insert((path, reference.span.start, reference.span.end))
                    {
                        locations.push((path.as_path(), document, reference.span));
                    }
                }
            }
        }
        locations
    }
}

fn add_diagnostic(
    messages: &mut BTreeMap<String, Vec<Value>>,
    document: &Document,
    diagnostic: &Diagnostic,
) {
    let diagnostics = messages.entry(document.uri.clone()).or_default();
    let severity = if diagnostic.is_warning() { 2 } else { 1 };
    let mut value = json!({
        "range": range(&document.source, diagnostic.span), "severity": severity,
        "code": diagnostic.code, "source": "wings", "message": diagnostic.message
    });
    if let Some(related) = diagnostic.related_span {
        value["relatedInformation"] = json!([{
            "location": {
                "uri": document.uri,
                "range": range(&document.source, related),
            },
            "message": "side effect occurs here"
        }]);
    }
    if !diagnostics.contains(&value) {
        diagnostics.push(value);
    }
}
