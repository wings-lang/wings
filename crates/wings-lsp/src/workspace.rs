use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::{Value, json};
use wings_project::{MANIFEST, Project, read_source_bounded};
use wings_sema::module::{
    EditorIndex, ModuleParseCache, ModuleSymbols, analyze_project_with_cache,
};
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
    pub fn new(
        entry: &Path,
        project: Project,
        buffers: &BTreeMap<PathBuf, Buffer>,
        parse_cache: &mut ModuleParseCache,
    ) -> Self {
        let mut index = EditorIndex::default();
        let mut watched = HashSet::new();
        let mut result = analyze_project_with_cache(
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
            parse_cache,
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_nsec: i64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        #[cfg(unix)]
        ino: meta.ino(),
        #[cfg(unix)]
        ctime_nsec: meta.ctime_nsec(),
    })
}

struct CachedProject {
    config: Result<Project, String>,
    tracked: Vec<(PathBuf, Option<FileStamp>)>,
}

impl CachedProject {
    fn build(source: &Path, config: Result<Project, String>) -> Self {
        let mut tracked_paths = BTreeSet::new();
        for dir in source.ancestors().skip(1) {
            let candidate = dir.join(MANIFEST);
            let exists = candidate.is_file();
            tracked_paths.insert(candidate);
            if exists {
                break;
            }
        }
        if let Ok(project) = &config {
            for manifest in project.local_manifests() {
                tracked_paths.insert(manifest);
            }
        }
        let tracked = tracked_paths
            .into_iter()
            .map(|path| {
                let stamp = file_stamp(&path);
                (path, stamp)
            })
            .collect();
        Self { config, tracked }
    }

    fn is_fresh(&self) -> bool {
        self.config.is_ok()
            && self
                .tracked
                .iter()
                .all(|(path, stamp)| file_stamp(path) == *stamp)
    }
}

#[derive(Default)]
pub(super) struct Workspace {
    pub buffers: BTreeMap<PathBuf, Buffer>,
    pub graphs: BTreeMap<PathBuf, Graph>,
    projects: HashMap<PathBuf, CachedProject>,
    parse_cache: ModuleParseCache,
    published: BTreeMap<String, Vec<Value>>,
    #[cfg(test)]
    discover_calls: usize,
    #[cfg(test)]
    graph_rebuilds: usize,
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
        if dirty.is_none() {
            self.projects.clear();
        }
        self.graphs.retain(|_, graph| {
            dirty
                .as_ref()
                .is_some_and(|path| !graph.watched.contains(path))
        });
        let mut active = HashSet::new();
        let mut active_dirs = HashSet::new();
        let mut validated_dirs = HashSet::new();
        let mut next = BTreeMap::<String, Vec<Value>>::new();
        for path in self.buffers.keys() {
            let config = if path.is_absolute() {
                let dir = path.parent().unwrap_or(path).to_owned();
                active_dirs.insert(dir.clone());
                if !validated_dirs.contains(&dir) {
                    let fresh = self.projects.get(&dir).is_some_and(CachedProject::is_fresh);
                    if !fresh {
                        #[cfg(test)]
                        {
                            self.discover_calls += 1;
                        }
                        let discovered = Project::discover(path);
                        self.projects
                            .insert(dir.clone(), CachedProject::build(path, discovered));
                    }
                    validated_dirs.insert(dir.clone());
                }
                self.projects
                    .get(&dir)
                    .map(|cached| cached.config.clone())
                    .unwrap_or_else(|| Ok(Project::default()))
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
                let graph = self.graphs.entry(root.to_owned()).or_insert_with(|| {
                    #[cfg(test)]
                    {
                        self.graph_rebuilds += 1;
                    }
                    Graph::new(root, project.clone(), &self.buffers, &mut self.parse_cache)
                });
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
        self.projects.retain(|dir, _| active_dirs.contains(dir));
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "wings-lsp-ws-{tag}-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn diag_codes(messages: &[Value], target_uri: &str) -> Vec<String> {
        messages
            .iter()
            .find(|m| m["params"]["uri"] == target_uri)
            .and_then(|m| m["params"]["diagnostics"].as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item["code"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn directory_project_cache_reuses_config_across_edits_and_tracks_unsaved_imports() {
        let root = TempDir::new("reuse");
        let dir = &root.0;
        fs::create_dir_all(dir.join("math")).unwrap();
        let version = env!("CARGO_PKG_VERSION");
        fs::write(
            dir.join("wings.json"),
            json!({"name":"app","kind":"app","wings":version,"entry":"main.wings","start":"Main","dependencies":{"math":{"path":"math"}}}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("math/wings.json"),
            json!({"name":"math","kind":"lib","wings":version,"entry":"lib.wings"}).to_string(),
        )
        .unwrap();
        fs::write(
            dir.join("math/lib.wings"),
            "pub fn sq(x: int) -> int => x * x\n",
        )
        .unwrap();

        let mut ws = Workspace::default();
        let mut imports = String::from("import \"@math\" { sq }\n");
        for i in 0..10 {
            let name = format!("m{i}.wings");
            let text = format!("pub fn f{i}(x: int) -> int => x + {i}\n");
            let path = dir.join(&name);
            fs::write(&path, &text).unwrap();
            imports.push_str(&format!("import \"./m{i}\" {{ f{i} }}\n"));
            ws.buffers.insert(
                path.clone(),
                Buffer {
                    uri: uri::file_uri(&path),
                    version: 1,
                    text,
                },
            );
        }
        let main_path = dir.join("main.wings");
        let main_uri = uri::file_uri(&main_path);
        let main_text =
            format!("{imports}actor Main {{ on run -> int => sq(2) + f0(1) + f9(1) }}\n");
        fs::write(&main_path, &main_text).unwrap();
        ws.buffers.insert(
            main_path.clone(),
            Buffer {
                uri: main_uri.clone(),
                version: 1,
                text: main_text.clone(),
            },
        );
        let math_path = dir.join("math/lib.wings");
        ws.buffers.insert(
            math_path.clone(),
            Buffer {
                uri: uri::file_uri(&math_path),
                version: 1,
                text: "pub fn sq(x: int) -> int => x * x\n".into(),
            },
        );

        // Initial refresh across 12 buffers in 2 directories discovers only once per directory.
        let init = ws.refresh(Some(&main_uri));
        assert!(diag_codes(&init, &main_uri).is_empty(), "{init:?}");
        assert_eq!(ws.discover_calls, 2);
        ws.discover_calls = 0;
        ws.graph_rebuilds = 0;

        // Repeated edits to `main.wings` trigger zero project discoveries and 1 graph rebuild each.
        for edit in 2..=11 {
            let buf = ws.buffers.get_mut(&main_path).unwrap();
            buf.version = edit;
            buf.text = main_text.replace("sq(2)", &format!("sq({edit})"));
            let msgs = ws.refresh(Some(&main_uri));
            assert!(diag_codes(&msgs, &main_uri).is_empty(), "{msgs:?}");
        }
        assert_eq!(ws.discover_calls, 0);
        assert_eq!(ws.graph_rebuilds, 10);

        // Unsaved edit to imported `m0.wings` propagates type error without re-discovering.
        let m0_path = dir.join("m0.wings");
        let m0_uri = uri::file_uri(&m0_path);
        {
            let buf = ws.buffers.get_mut(&m0_path).unwrap();
            buf.version = 2;
            buf.text = "pub fn f0(x: int) -> bool => x == 0\n".into();
        }
        let broken = ws.refresh(Some(&m0_uri));
        assert!(
            diag_codes(&broken, &main_uri)
                .iter()
                .any(|c| c == "T005" || c == "T003"),
            "{broken:?}"
        );
        assert_eq!(ws.discover_calls, 0);

        {
            let buf = ws.buffers.get_mut(&m0_path).unwrap();
            buf.version = 3;
            buf.text = "pub fn f0(x: int) -> int => x + 0\n".into();
        }
        let fixed = ws.refresh(Some(&m0_uri));
        assert!(diag_codes(&fixed, &main_uri).is_empty(), "{fixed:?}");
        assert_eq!(ws.discover_calls, 0);

        // `refresh(None)` (`didSave`/`didChangeWatchedFiles`) clears cache and discovers 1 per dir.
        let _ = ws.refresh(None);
        assert_eq!(ws.discover_calls, 2);
    }

    #[test]
    fn directory_project_cache_invalidates_on_manifest_create_modify_and_delete() {
        let root = TempDir::new("lifecycle");
        let dir = &root.0;
        fs::create_dir_all(dir.join("math")).unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let main_path = dir.join("main.wings");
        let main_uri = uri::file_uri(&main_path);
        let main_text = "import \"@math\" { sq }\nactor Main { on run -> int => sq(3) }\n";
        fs::write(&main_path, main_text).unwrap();
        fs::write(
            dir.join("math/lib.wings"),
            "pub fn sq(x: int) -> int => x * x\n",
        )
        .unwrap();

        let mut ws = Workspace::default();
        ws.buffers.insert(
            main_path.clone(),
            Buffer {
                uri: main_uri.clone(),
                version: 1,
                text: main_text.into(),
            },
        );

        // 1. Before `wings.json` exists, `@math` fails to resolve.
        let before_manifest = ws.refresh(Some(&main_uri));
        assert!(!diag_codes(&before_manifest, &main_uri).is_empty());

        // 2. Creating root + dependency manifests on disk invalidates the cached dir immediately.
        let valid_root = json!({
            "name": "app", "kind": "app", "wings": version,
            "entry": "main.wings", "start": "Main",
            "dependencies": { "math": { "path": "math" } }
        })
        .to_string();
        let valid_math = json!({
            "name": "math", "kind": "lib", "wings": version, "entry": "lib.wings"
        })
        .to_string();
        fs::write(dir.join("wings.json"), &valid_root).unwrap();
        fs::write(dir.join("math/wings.json"), &valid_math).unwrap();
        ws.buffers.get_mut(&main_path).unwrap().version = 2;
        let created = ws.refresh(Some(&main_uri));
        assert!(diag_codes(&created, &main_uri).is_empty(), "{created:?}");

        // 3. Modifying root `wings.json` to invalid JSON is detected immediately.
        fs::write(dir.join("wings.json"), "{").unwrap();
        ws.buffers.get_mut(&main_path).unwrap().version = 3;
        let broken_root = ws.refresh(Some(&main_uri));
        assert!(
            diag_codes(&broken_root, &main_uri)
                .iter()
                .any(|c| c == "M010"),
            "{broken_root:?}"
        );

        // 4. Restoring root and breaking dependency `math/wings.json` is detected immediately.
        fs::write(dir.join("wings.json"), &valid_root).unwrap();
        ws.buffers.get_mut(&main_path).unwrap().version = 4;
        let restored = ws.refresh(Some(&main_uri));
        assert!(diag_codes(&restored, &main_uri).is_empty(), "{restored:?}");

        fs::write(dir.join("math/wings.json"), "{").unwrap();
        ws.buffers.get_mut(&main_path).unwrap().version = 5;
        let broken_dep = ws.refresh(Some(&main_uri));
        assert!(
            diag_codes(&broken_dep, &main_uri)
                .iter()
                .any(|c| c == "M010"),
            "{broken_dep:?}"
        );

        // 5. Fixing dependency manifest recovers automatically without `didSave`.
        fs::write(dir.join("math/wings.json"), &valid_math).unwrap();
        ws.buffers.get_mut(&main_path).unwrap().version = 6;
        let recovered = ws.refresh(Some(&main_uri));
        assert!(
            diag_codes(&recovered, &main_uri).is_empty(),
            "{recovered:?}"
        );

        // 6. Deleting root `wings.json` invalidates cache and reverts to standalone mode.
        fs::remove_file(dir.join("wings.json")).unwrap();
        ws.buffers.get_mut(&main_path).unwrap().version = 7;
        let deleted = ws.refresh(Some(&main_uri));
        assert!(
            !diag_codes(&deleted, &main_uri).is_empty(),
            "deleting wings.json must invalidate package resolution"
        );
    }

    #[test]
    fn parse_cache_reuses_unchanged_modules_and_tracks_live_edits_with_bounded_capacity() {
        let root = TempDir::new("parse-cache");
        let dir = &root.0;
        let helper_a = dir.join("helper_a.wings");
        let helper_b = dir.join("helper_b.wings");
        let main_path = dir.join("main.wings");

        fs::write(&helper_a, "pub fn one() -> int => 1\n").unwrap();
        fs::write(&helper_b, "pub fn two() -> int => 2\n").unwrap();
        let main_v1 = "import \"./helper_a\" { one }\nimport \"./helper_b\" { two }\nactor Main { pub on run -> int => one() + two() }\n";
        fs::write(&main_path, main_v1).unwrap();

        let main_uri = uri::file_uri(&main_path);
        let mut ws = Workspace::default();
        ws.buffers.insert(
            main_path.clone(),
            Buffer {
                uri: main_uri.clone(),
                version: 1,
                text: main_v1.into(),
            },
        );
        let initial = ws.refresh(Some(&main_uri));
        assert!(diag_codes(&initial, &main_uri).is_empty(), "{initial:?}");
        assert_eq!(ws.parse_cache.misses(), 3);
        assert_eq!(ws.parse_cache.hits(), 0);

        // Edit only `main.wings`: unchanged `helper_a` and `helper_b` must hit AST cache.
        let main_v2 = "import \"./helper_a\" { one }\nimport \"./helper_b\" { two }\nactor Main { pub on run -> int => one() + two() + 10 }\n";
        let buf = ws.buffers.get_mut(&main_path).unwrap();
        buf.version = 2;
        buf.text = main_v2.into();
        let edited = ws.refresh(Some(&main_uri));
        assert!(diag_codes(&edited, &main_uri).is_empty(), "{edited:?}");
        assert_eq!(
            ws.parse_cache.misses(),
            4,
            "only the edited main module should be re-parsed"
        );
        assert_eq!(
            ws.parse_cache.hits(),
            2,
            "both unchanged helper modules must hit the AST parse cache"
        );
        let (_, doc) = ws.get(&main_uri).unwrap();
        assert_eq!(doc.source.text(), main_v2);

        // Introduce a type error in `main.wings` and confirm diagnostics reflect latest buffer.
        let main_v3 = "import \"./helper_a\" { one }\nimport \"./helper_b\" { two }\nactor Main { pub on run -> int => \"bad\" }\n";
        let buf = ws.buffers.get_mut(&main_path).unwrap();
        buf.version = 3;
        buf.text = main_v3.into();
        let errored = ws.refresh(Some(&main_uri));
        assert!(!diag_codes(&errored, &main_uri).is_empty());
        assert_eq!(ws.parse_cache.misses(), 5);
        assert_eq!(ws.parse_cache.hits(), 4);

        // Verify bounded cache capacity evicts oldest entries.
        let mut small = ModuleParseCache::new(2);
        let _ = small.parse(Path::new("a.wings"), "pub fn a() -> int => 1");
        let _ = small.parse(Path::new("b.wings"), "pub fn b() -> int => 2");
        assert_eq!(small.len(), 2);
        let _ = small.parse(Path::new("c.wings"), "pub fn c() -> int => 3");
        assert_eq!(small.len(), 2);
    }
}
