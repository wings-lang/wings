use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub use crate::module_support::{normalize_path, read_source_bounded, resolve_import_path};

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

/// Read-only project layout consumed by semantic module analysis without
/// coupling `wings-sema` to package discovery, manifest IO, or archive formats.
pub trait ProjectView {
    fn entry(&self) -> Option<&Path> {
        None
    }

    fn target(&self) -> Option<&Target> {
        None
    }

    fn http_route(&self) -> Option<&str> {
        None
    }

    fn rpc(&self) -> Option<&[String]> {
        None
    }

    fn owner_root(&self, _path: &Path) -> Option<&Path> {
        None
    }

    fn root_exports(&self, _entry: &Path) -> Vec<(String, PathBuf)> {
        Vec::new()
    }

    fn library_entries(&self) -> Vec<&Path> {
        Vec::new()
    }

    fn package_keys(&self) -> BTreeMap<&Path, Vec<&str>> {
        BTreeMap::new()
    }

    fn resolve(&self, from: &Path, spec: &str) -> Result<PathBuf, String> {
        Ok(resolve_import_path(from, spec))
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EmptyProject;

impl ProjectView for EmptyProject {}
