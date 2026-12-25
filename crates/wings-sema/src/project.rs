pub mod archive;
mod capabilities;
mod manifest;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::module_support::resolve_import_path;
pub use crate::module_support::{normalize_path, read_source_bounded};
pub use capabilities::PackageCapabilities;
pub use manifest::{Dependency, MANIFEST, Manifest, PackageKind};

const MAX_PACKAGES: usize = 128;
const MAX_EDGES: usize = 512;
const MAX_DEPTH: usize = 32;

pub fn valid_capability(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    App(String),
    Lib,
    Internal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Package {
    name: String,
    archive: Option<Arc<archive::Archive>>,
    entry: PathBuf,
    exports: BTreeMap<String, PathBuf>,
    dependencies: BTreeMap<String, PathBuf>,
    depth: usize,
}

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

    pub(crate) fn owner_root(&self, path: &Path) -> Option<&Path> {
        self.owner(path).map(|(root, _)| root.as_path())
    }

    fn owner(&self, path: &Path) -> Option<(&PathBuf, &Package)> {
        path.ancestors()
            .find_map(|root| self.packages.get_key_value(root))
    }

    pub fn is_remote(&self, path: &Path) -> bool {
        self.owner(path)
            .is_some_and(|(_, package)| package.archive.is_some())
    }

    pub(crate) fn source(&self, path: &Path) -> Option<Result<String, String>> {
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

    pub(crate) fn root_exports(&self, entry: &Path) -> Vec<(String, PathBuf)> {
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

    pub(crate) fn library_entries(&self) -> impl Iterator<Item = &Path> {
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
    }

    pub(crate) fn package_keys(&self) -> BTreeMap<&Path, Vec<&str>> {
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

    pub(crate) fn resolve(&self, from: &Path, spec: &str) -> Result<PathBuf, String> {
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

fn check_source(
    root: &Path,
    path: &Path,
    archive: Option<&archive::Archive>,
) -> Result<(), String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| format!("source outside package: {}", path.display()))?;
    if relative.starts_with("vendor") || path.extension().is_none_or(|ext| ext != "wings") {
        return Err(format!(
            "expected a package .wings source: {}",
            path.display()
        ));
    }
    for parent in path.ancestors().take_while(|parent| *parent != root) {
        if let Some(archive) = archive {
            if parent != path
                && archive
                    .files
                    .contains_key(&parent.strip_prefix(root).unwrap().join(MANIFEST))
            {
                return Err(format!(
                    "source crosses a package boundary: {}",
                    path.display()
                ));
            }
            continue;
        }
        if parent.is_symlink()
            || (parent != path
                && parent
                    .join(MANIFEST)
                    .try_exists()
                    .map_err(|err| err.to_string())?)
        {
            return Err(format!(
                "source crosses a package boundary or symlink: {}",
                path.display()
            ));
        }
    }
    Ok(())
}

type LoadArchive<'loader> = dyn FnMut(Option<&str>, &str) -> Result<Arc<[u8]>, String> + 'loader;

struct Graph<'graph> {
    root: &'graph Path,
    frozen: bool,
    load: &'graph mut LoadArchive<'graph>,
    budget: archive::Budget,
    packages: BTreeMap<PathBuf, Package>,
    visiting: BTreeSet<PathBuf>,
    edges: usize,
}

impl Graph<'_> {
    fn visit(
        &mut self,
        root: &Path,
        initial: Option<Manifest>,
        remote: Option<(Option<&str>, &str)>,
    ) -> Result<usize, String> {
        if let Some(package) = self.packages.get(root) {
            if package.archive.is_some() != remote.is_some() {
                return Err("local and remote package roots overlap".into());
            }
            return Ok(package.depth);
        }
        if !self.visiting.insert(root.to_owned()) {
            return Err(format!("cyclic package dependency at {}", root.display()));
        }
        if self.visiting.len() > MAX_DEPTH + 1
            || self.visiting.len() + self.packages.len() > MAX_PACKAGES
        {
            return Err("package graph exceeds 32 levels or 128 packages".into());
        }
        let mut archive = None;
        let manifest = match initial {
            Some(manifest) => manifest,
            None => {
                let manifest = if let Some((url, hash)) = remote {
                    let bytes = (self.load)(url, hash)?;
                    let (contents, manifest) = self
                        .budget
                        .decode(&bytes, hash)
                        .map_err(|err| format!("{} ({hash}): {err}", url.unwrap_or("vendor")))?;
                    archive = Some(Arc::new(contents));
                    manifest
                } else {
                    Manifest::read(&root.join(MANIFEST))?
                };
                if manifest.kind != PackageKind::Lib {
                    return Err(format!(
                        "{} is an app; dependencies must be libraries",
                        root.display()
                    ));
                }
                manifest
            }
        };
        let resolve_entry = |relative: &Path| -> Result<PathBuf, String> {
            let entry = normalize_path(&root.join(relative));
            check_source(root, &entry, archive.as_deref())?;
            if !archive.as_ref().map_or_else(
                || entry.is_file(),
                |contents| {
                    contents
                        .files
                        .contains_key(entry.strip_prefix(root).unwrap())
                },
            ) {
                return Err(format!("missing package entry: {}", entry.display()));
            }
            Ok(entry)
        };
        let entry = resolve_entry(&manifest.entry)?;
        let mut exports = BTreeMap::new();
        for (name, path) in manifest.exports {
            exports.insert(name, resolve_entry(&path)?);
        }
        self.edges += manifest.dependencies.len();
        if self.edges > MAX_EDGES {
            return Err("package graph exceeds 512 dependencies".into());
        }
        let mut dependencies = BTreeMap::new();
        let mut depth = 0;
        for (alias, dependency) in manifest.dependencies {
            let (directory, source) = match &dependency {
                Dependency::Local { path } => {
                    if self.frozen || remote.is_some() {
                        return Err(format!(
                            "@{alias}: path dependencies forbidden in remote or frozen packages"
                        ));
                    }
                    (normalize_path(&root.join(path)), None)
                }
                Dependency::Remote { url, hash } => (
                    self.root.join("vendor/sha256").join(archive::digest(hash)?),
                    Some((Some(url.as_str()), hash.as_str())),
                ),
                Dependency::Vendored { vendor } => {
                    if remote.is_some() || root != self.root {
                        return Err(format!("@{alias}: vendor pins require a root manifest"));
                    }
                    let directory = self
                        .root
                        .join("vendor/sha256")
                        .join(archive::digest(vendor)?);
                    if self.packages.contains_key(&directory) {
                        (self.load)(None, vendor)?;
                    }
                    (directory, Some((None, vendor.as_str())))
                }
            };
            let child_depth = self
                .visit(&directory, None, source)
                .map_err(|err| format!("@{alias}: {err}"))?;
            depth = depth.max(child_depth + 1);
            if depth > MAX_DEPTH {
                return Err("package depth exceeds 32".into());
            }
            dependencies.insert(alias, self.packages[&directory].entry.clone());
        }
        self.visiting.remove(root);
        self.packages.insert(
            root.to_owned(),
            Package {
                name: manifest.name,
                archive,
                entry,
                exports,
                dependencies,
                depth,
            },
        );
        Ok(depth)
    }
}
