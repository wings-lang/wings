use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::module_support::resolve_import_path;
pub use crate::module_support::{normalize_path, read_source_bounded};

pub const MANIFEST: &str = "wings.json";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    entry: PathBuf,
    #[serde(default)]
    dependencies: BTreeMap<String, PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Project {
    pub entry: Option<PathBuf>,
    dependencies: BTreeMap<String, PathBuf>,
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
            let manifest = directory.join(MANIFEST);
            if manifest.try_exists().map_err(|err| err.to_string())? {
                return Self::load(&manifest);
            }
        }
        Ok(Self::default())
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        Self::read(path).map_err(|err| format!("failed to load {}: {err}", path.display()))
    }

    fn read(path: &Path) -> Result<Self, String> {
        if !path.metadata().map_err(|err| err.to_string())?.is_file() {
            return Err("expected a regular project manifest".into());
        }
        let mut data = Vec::new();
        fs::File::open(path)
            .map_err(|err| err.to_string())?
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(|err| err.to_string())?;
        if data.len() as u64 > MAX_MANIFEST_BYTES {
            return Err("manifest exceeds 64 KiB".into());
        }
        let manifest: Manifest = serde_json::from_slice(&data).map_err(|err| err.to_string())?;
        let root = path.parent().unwrap_or(Path::new(""));
        let resolve = |file: &Path| {
            if file.is_absolute() || file.extension().is_none_or(|ext| ext != "wings") {
                return Err(format!(
                    "expected a relative .wings path, got '{}'",
                    file.display()
                ));
            }
            Ok(normalize_path(&root.join(file)))
        };
        let mut dependencies = BTreeMap::new();
        for (alias, file) in manifest.dependencies {
            if alias.is_empty()
                || !alias
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            {
                return Err(format!("invalid local dependency name '{alias}'"));
            }
            dependencies.insert(alias, resolve(&file)?);
        }
        Ok(Self {
            entry: Some(resolve(&manifest.entry)?),
            dependencies,
        })
    }

    pub(crate) fn resolve(&self, from: &Path, spec: &str) -> Option<PathBuf> {
        match spec.strip_prefix('@') {
            Some(alias) => self.dependencies.get(alias).cloned(),
            None => Some(resolve_import_path(from, spec)),
        }
    }
}
