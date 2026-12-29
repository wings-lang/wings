//! Offline Wings package discovery, manifest loading, bounded archive unpacking,
//! and project-backed semantic analysis entrypoints shared by `wings-compiler`
//! and `wings-lsp`.

pub mod archive;
mod capabilities;
mod graph;
mod manifest;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use capabilities::PackageCapabilities;
use graph::{Graph, check_source};
pub use manifest::{Dependency, MANIFEST, Manifest, PackageKind};
use wings_sema::module::{TestCaseInfo, analyze_project_with, analyze_tests_with, public_api_with};
pub use wings_sema::project::{
    EmptyProject, ProjectView, Target, normalize_path, read_source_bounded, resolve_import_path,
    valid_capability,
};
use wings_sema::{ModuleAnalysis, ModuleDiagnostic};
use wings_source::{Diagnostic, Span};

const MAX_PACKAGES: usize = 128;
const MAX_EDGES: usize = 512;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Package {
    pub(crate) name: String,
    pub(crate) archive: Option<Arc<archive::Archive>>,
    pub(crate) entry: PathBuf,
    pub(crate) exports: BTreeMap<String, PathBuf>,
    pub(crate) dependencies: BTreeMap<String, PathBuf>,
    pub(crate) depth: usize,
}

type LoadArchive<'loader> = dyn FnMut(Option<&str>, &str) -> Result<Arc<[u8]>, String> + 'loader;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Project {
    pub http_route: Option<String>,
    pub rpc: Option<Vec<String>>,
    pub entry: Option<PathBuf>,
    pub target: Option<Target>,
    packages: BTreeMap<PathBuf, Package>,
}

impl Project {
    pub fn input(path: &Path, frozen: bool) -> Result<(PathBuf, Self), String> {
        let manifest = if path.is_dir() {
            path.join(MANIFEST)
        } else if path.file_name().is_some_and(|name| name == MANIFEST) {
            path.to_owned()
        } else {
            let project = Self::discover_with(path, frozen)?;
            if frozen && project.entry.is_none() {
                return Err("--frozen requires a package".into());
            }
            let entry = if project.entry.is_some() {
                std::path::absolute(path).map_err(|err| err.to_string())?
            } else {
                path.to_owned()
            };
            return Ok((entry, project));
        };
        let project = Self::offline(&manifest, Manifest::read(&manifest)?, frozen)?;
        let entry = project.entry.clone().ok_or("missing project entry")?;
        Ok((entry, project))
    }

    pub fn local_inputs(input: &Path, frozen: bool) -> Result<Vec<(PathBuf, String)>, String> {
        let (entry, project) = Self::input(input, frozen)?;
        if project.is_remote(&entry) || entry.extension().is_none_or(|ext| ext != "wings") {
            return Err("expected a local .wings source".into());
        }
        if !input.is_dir() && input.file_name().is_none_or(|name| name != MANIFEST) {
            if !entry.symlink_metadata().is_ok_and(|info| info.is_file()) {
                return Err(format!(
                    "{}: expected a regular file, not a symlink",
                    entry.display()
                ));
            }
            let source = read_source_bounded(&entry)?;
            return Ok(vec![(entry, source)]);
        }
        let root = project.owner_root(&entry).ok_or("missing package root")?;
        let mut sources = capabilities::local_sources(root)?;
        let position = sources
            .iter()
            .position(|(path, _)| *path == entry)
            .ok_or_else(|| {
                format!(
                    "package entry {} is missing or excluded from source discovery",
                    entry.display()
                )
            })?;
        sources[..=position].rotate_right(1);
        Ok(sources)
    }

    pub fn discover(source: &Path) -> Result<Self, String> {
        Self::discover_with(source, false)
    }

    fn discover_with(source: &Path, frozen: bool) -> Result<Self, String> {
        let source = normalize_path(&std::path::absolute(source).map_err(|err| err.to_string())?);
        for directory in source.ancestors().skip(1) {
            let path = directory.join(MANIFEST);
            if path.try_exists().map_err(|err| err.to_string())? {
                return Self::offline(&path, Manifest::read(&path)?, frozen);
            }
        }
        Ok(Self::default())
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        Self::from_manifest(path, Manifest::read(path)?)
    }

    pub fn from_manifest(path: &Path, manifest: Manifest) -> Result<Self, String> {
        Self::offline(path, manifest, false)
    }

    fn offline(path: &Path, manifest: Manifest, frozen: bool) -> Result<Self, String> {
        let root = path.parent().ok_or("missing package directory")?;
        Self::resolve_with(path, manifest, frozen, &mut |url, hash| {
            if url.is_none() {
                return archive::cached(root, hash, true)?
                    .map(Arc::from)
                    .ok_or_else(|| format!("missing vendored archive {hash}"));
            }
            archive::cached(root, hash, frozen)?
                .ok_or_else(|| {
                    format!(
                        "missing {hash}; run `wings fetch {}{}`",
                        root.display(),
                        if frozen { " --vendor" } else { "" }
                    )
                })
                .map(Arc::from)
        })
    }

    pub fn resolve_with(
        path: &Path,
        manifest: Manifest,
        frozen: bool,
        load: &mut LoadArchive<'_>,
    ) -> Result<Self, String> {
        manifest.validate()?;
        let path = std::path::absolute(path).map_err(|err| err.to_string())?;
        let root = normalize_path(path.parent().ok_or("missing package directory")?);
        let target = manifest.start.clone().map_or(Target::Lib, Target::App);
        let mut graph = Graph {
            packages: BTreeMap::new(),
            visiting: BTreeSet::new(),
            edges: 0,
            root: &root,
            frozen,
            load,
            budget: archive::Budget::default(),
        };
        let http_route = manifest.http_route.clone();
        let rpc = (manifest.kind == PackageKind::App)
            .then(|| manifest.rpc.clone())
            .flatten();
        graph.visit(&root, Some(manifest), None)?;
        Ok(Self {
            http_route,
            rpc,
            entry: Some(graph.packages[&root].entry.clone()),
            target: Some(target),
            packages: graph.packages,
        })
    }

    /// Scans every `.wings` source in each resolved package for host capability
    /// calls (`hostcall`, `hostcall_async`, `native_async`). Used for dependency
    /// review because this is independent of application reachability pruning.
    pub fn package_capabilities(&self) -> Result<Vec<PackageCapabilities>, String> {
        let labels = self.package_labels();
        let mut packages = Vec::with_capacity(self.packages.len());
        for (root, package) in &self.packages {
            let label = labels
                .get(root)
                .cloned()
                .unwrap_or_else(|| package.name.clone());
            let capabilities = capabilities::scan_package(package, root)
                .map_err(|err| format!("{label}: {err}"))?;
            packages.push(PackageCapabilities {
                label,
                capabilities,
            });
        }
        packages.sort_by(|left, right| left.label.cmp(&right.label));
        Ok(packages)
    }

    fn package_labels(&self) -> BTreeMap<PathBuf, String> {
        let Some(entry) = self.entry.as_deref() else {
            return BTreeMap::new();
        };
        let by_entry: BTreeMap<_, _> = self
            .packages
            .iter()
            .map(|(root, package)| (package.entry.as_path(), (root.as_path(), package)))
            .collect();
        let mut queue = VecDeque::from([(entry, Vec::<String>::new())]);
        let mut labels = BTreeMap::new();
        while let Some((entry, aliases)) = queue.pop_front() {
            let Some(&(root, package)) = by_entry.get(entry) else {
                continue;
            };
            if labels.contains_key(root) {
                continue;
            }
            let label = if aliases.is_empty() {
                package.name.clone()
            } else {
                aliases
                    .iter()
                    .map(|alias| format!("@{alias}"))
                    .collect::<Vec<_>>()
                    .join("/")
            };
            labels.insert(root.to_path_buf(), label);
            for (alias, child) in &package.dependencies {
                let mut path = aliases.clone();
                path.push(alias.clone());
                queue.push_back((child.as_path(), path));
            }
        }
        labels
    }

    pub fn hashes(&self) -> impl Iterator<Item = &str> {
        self.packages.values().filter_map(|package| {
            package
                .archive
                .as_ref()
                .map(|archive| archive.hash.as_str())
        })
    }

    pub fn local_manifests(&self) -> Vec<PathBuf> {
        self.packages
            .iter()
            .filter(|(_, package)| package.archive.is_none())
            .map(|(root, _)| root.join(MANIFEST))
            .collect()
    }

    fn owner(&self, path: &Path) -> Option<(&PathBuf, &Package)> {
        path.ancestors()
            .find_map(|root| self.packages.get_key_value(root))
    }

    pub fn is_remote(&self, path: &Path) -> bool {
        self.owner(path)
            .is_some_and(|(_, package)| package.archive.is_some())
    }

    pub fn source(&self, path: &Path) -> Option<Result<String, String>> {
        let (root, package) = self.owner(path)?;
        let archive = package.archive.as_ref()?;
        let relative = path.strip_prefix(root).ok()?;
        Some(
            archive
                .files
                .get(relative)
                .ok_or_else(|| format!("missing {} in {}", relative.display(), archive.hash))
                .and_then(|data| {
                    if data.len() > wings_syntax::MAX_SOURCE_BYTES {
                        return Err("source exceeds size limit".into());
                    }
                    String::from_utf8(data.clone()).map_err(|err| err.to_string())
                }),
        )
    }

    pub fn read_source(&self, path: &Path) -> Result<String, String> {
        self.source(path)
            .unwrap_or_else(|| read_source_bounded(path))
    }
}

impl ProjectView for Project {
    fn entry(&self) -> Option<&Path> {
        self.entry.as_deref()
    }

    fn target(&self) -> Option<&Target> {
        self.target.as_ref()
    }

    fn http_route(&self) -> Option<&str> {
        self.http_route.as_deref()
    }

    fn rpc(&self) -> Option<&[String]> {
        self.rpc.as_deref()
    }

    fn owner_root(&self, path: &Path) -> Option<&Path> {
        self.owner(path).map(|(root, _)| root.as_path())
    }

    fn root_exports(&self, entry: &Path) -> Vec<(String, PathBuf)> {
        if !matches!(self.target, Some(Target::Lib)) || self.entry.as_deref() != Some(entry) {
            return Vec::new();
        }
        let Some((_, package)) = self.owner(entry) else {
            return Vec::new();
        };
        package
            .exports
            .iter()
            .map(|(alias, path)| (alias.clone(), path.clone()))
            .collect()
    }

    fn library_entries(&self) -> Vec<&Path> {
        self.packages
            .values()
            .flat_map(|package| {
                std::iter::once(package.entry.as_path())
                    .chain(package.exports.values().map(PathBuf::as_path))
            })
            .filter(|entry| {
                !matches!(self.target, Some(Target::App(_)))
                    || Some(*entry) != self.entry.as_deref()
            })
            .collect()
    }

    fn package_keys(&self) -> BTreeMap<&Path, Vec<&str>> {
        let mut keys = BTreeMap::new();
        let Some(entry) = self.entry.as_deref() else {
            return keys;
        };
        let by_entry: BTreeMap<_, _> = self
            .packages
            .iter()
            .map(|(root, package)| (package.entry.as_path(), (root.as_path(), package)))
            .collect();
        let mut queue = VecDeque::from([(entry, Vec::new())]);
        while let Some((entry, aliases)) = queue.pop_front() {
            let Some(&(root, package)) = by_entry.get(entry) else {
                continue;
            };
            if keys.contains_key(root) {
                continue;
            }
            for (alias, child) in &package.dependencies {
                let mut path = aliases.clone();
                path.push(alias.as_str());
                queue.push_back((child, path));
            }
            keys.insert(
                root,
                package
                    .archive
                    .as_ref()
                    .map_or(aliases, |archive| vec![archive.hash.as_str()]),
            );
        }
        keys
    }

    fn resolve(&self, from: &Path, spec: &str) -> Result<PathBuf, String> {
        let owner = self.owner(from);
        if let Some(alias) = spec.strip_prefix('@') {
            let (alias, export) = alias
                .split_once('/')
                .map_or((alias, None), |(name, key)| (name, Some(key)));
            let entry = owner
                .and_then(|(_, package)| package.dependencies.get(alias))
                .ok_or_else(|| format!("unknown local dependency '{spec}'"))?;
            return match export {
                None => Ok(entry.clone()),
                Some(key) => self
                    .owner(entry)
                    .and_then(|(_, package)| package.exports.get(key))
                    .cloned()
                    .ok_or_else(|| format!("unknown library entry '{spec}'")),
            };
        }
        let path = resolve_import_path(from, spec);
        if let Some((root, package)) = owner {
            if Path::new(spec).is_absolute() {
                return Err("package imports must be relative".into());
            }
            check_source(root, &path, package.archive.as_deref())?;
        }
        Ok(path)
    }
}

pub fn analyze_file(entry: &Path) -> ModuleAnalysis {
    analyze_input(entry, false)
}

pub fn analyze_input(entry: &Path, frozen: bool) -> ModuleAnalysis {
    match Project::input(entry, frozen) {
        Ok((path, project)) => {
            analyze_project_with(&path, &project, |file| project.read_source(file), None)
        }
        Err(message) => ModuleAnalysis {
            entry: entry.to_owned(),
            sources: HashMap::new(),
            diagnostics: vec![ModuleDiagnostic {
                path: entry.to_owned(),
                diagnostic: Diagnostic::error("M010", message, Span::default()),
            }],
            analysis: None,
        },
    }
}

pub fn public_api(input: &Path) -> Result<(ModuleAnalysis, Vec<String>), String> {
    let (entry, project) = Project::input(input, false)?;
    Ok(public_api_with(&entry, &project, |file| {
        project.read_source(file)
    }))
}

pub fn analyze_tests(
    path: &Path,
    frozen: bool,
    mock_host: Option<&str>,
    reject_host: Option<&str>,
) -> Result<(ModuleAnalysis, Vec<TestCaseInfo>), String> {
    let (entry, project) = Project::input(path, frozen)?;
    Ok(analyze_tests_with(
        &entry,
        &project,
        |file| project.read_source(file),
        mock_host,
        reject_host,
    ))
}
