mod manifest;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::module_support::resolve_import_path;
pub use crate::module_support::{normalize_path, read_source_bounded};
pub use manifest::{Dependency, MANIFEST, Manifest, PackageKind};

const MAX_PACKAGES: usize = 128;
const MAX_EDGES: usize = 512;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    App(String),
    Lib,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Package {
    entry: PathBuf,
    dependencies: BTreeMap<String, PathBuf>,
    depth: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Project {
    pub entry: Option<PathBuf>,
    pub target: Option<Target>,
    packages: BTreeMap<PathBuf, Package>,
}

impl Project {
    pub(crate) fn input(path: &Path) -> Result<(PathBuf, Self), String> {
        let manifest = if path.is_dir() {
            path.join(MANIFEST)
        } else if path.file_name().is_some_and(|name| name == MANIFEST) {
            path.to_owned()
        } else {
            let project = Self::discover(path)?;
            let entry = if project.entry.is_some() {
                std::path::absolute(path).map_err(|err| err.to_string())?
            } else {
                path.to_owned()
            };
            return Ok((entry, project));
        };
        let project = Self::load(&manifest)?;
        let entry = project.entry.clone().ok_or("missing project entry")?;
        Ok((entry, project))
    }

    pub fn discover(source: &Path) -> Result<Self, String> {
        let source = normalize_path(&std::path::absolute(source).map_err(|err| err.to_string())?);
        for directory in source.ancestors().skip(1) {
            let path = directory.join(MANIFEST);
            if path.try_exists().map_err(|err| err.to_string())? {
                return Self::load(&path);
            }
        }
        Ok(Self::default())
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        Self::from_manifest(path, Manifest::read(path)?)
    }

    pub fn from_manifest(path: &Path, manifest: Manifest) -> Result<Self, String> {
        manifest.validate()?;
        let path = std::path::absolute(path).map_err(|err| err.to_string())?;
        let root = normalize_path(path.parent().ok_or("missing package directory")?);
        let target = manifest.start.clone().map_or(Target::Lib, Target::App);
        let mut graph = Graph::default();
        graph.visit(&root, Some(manifest))?;
        Ok(Self {
            entry: Some(graph.packages[&root].entry.clone()),
            target: Some(target),
            packages: graph.packages,
        })
    }

    pub(crate) fn library_entries(&self) -> impl Iterator<Item = &Path> {
        self.packages
            .values()
            .map(|package| package.entry.as_path())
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
            keys.insert(root, aliases);
        }
        keys
    }

    pub(crate) fn resolve(&self, from: &Path, spec: &str) -> Result<PathBuf, String> {
        let owner = from
            .ancestors()
            .find_map(|root| self.packages.get_key_value(root));
        if let Some(alias) = spec.strip_prefix('@') {
            return owner
                .and_then(|(_, package)| package.dependencies.get(alias))
                .cloned()
                .ok_or_else(|| format!("unknown local dependency '{spec}'"));
        }
        let path = resolve_import_path(from, spec);
        if let Some((root, _)) = owner {
            if Path::new(spec).is_absolute() {
                return Err("package imports must be relative".into());
            }
            check_source(root, &path)?;
        }
        Ok(path)
    }
}

fn check_source(root: &Path, path: &Path) -> Result<(), String> {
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

#[derive(Default)]
struct Graph {
    packages: BTreeMap<PathBuf, Package>,
    visiting: BTreeSet<PathBuf>,
    edges: usize,
}

impl Graph {
    fn visit(&mut self, root: &Path, initial: Option<Manifest>) -> Result<usize, String> {
        if let Some(package) = self.packages.get(root) {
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
        let manifest = match initial {
            Some(manifest) => manifest,
            None => {
                let manifest = Manifest::read(&root.join(MANIFEST))?;
                if manifest.kind != PackageKind::Lib {
                    return Err(format!(
                        "{} is an app; dependencies must be libraries",
                        root.display()
                    ));
                }
                manifest
            }
        };
        let entry = normalize_path(&root.join(&manifest.entry));
        check_source(root, &entry)?;
        if !entry.is_file() {
            return Err(format!("missing package entry: {}", entry.display()));
        }
        self.edges += manifest.dependencies.len();
        if self.edges > MAX_EDGES {
            return Err("package graph exceeds 512 dependencies".into());
        }
        let mut dependencies = BTreeMap::new();
        let mut depth = 0;
        for (alias, dependency) in manifest.dependencies {
            let directory = normalize_path(&root.join(dependency.path));
            let child_depth = self
                .visit(&directory, None)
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
                entry,
                dependencies,
                depth,
            },
        );
        Ok(depth)
    }
}
