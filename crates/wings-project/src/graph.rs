use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::{
    Dependency, LoadArchive, MANIFEST, MAX_DEPTH, MAX_EDGES, MAX_PACKAGES, Manifest, Package,
    PackageKind, archive, normalize_path,
};

pub(crate) fn check_source(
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

pub(crate) struct Graph<'graph> {
    pub(crate) root: &'graph Path,
    pub(crate) frozen: bool,
    pub(crate) load: &'graph mut LoadArchive<'graph>,
    pub(crate) budget: archive::Budget,
    pub(crate) packages: BTreeMap<PathBuf, Package>,
    pub(crate) visiting: BTreeSet<PathBuf>,
    pub(crate) edges: usize,
}

impl Graph<'_> {
    pub(crate) fn visit(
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
