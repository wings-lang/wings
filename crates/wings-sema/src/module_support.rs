use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use wings_syntax::MAX_SOURCE_BYTES;

pub(crate) struct ModuleVisibility {
    pub(crate) local_struct_count: usize,
    pub(crate) local_enum_count: usize,
    pub(crate) local_service_count: usize,
    pub(crate) local_const_count: usize,
    pub(crate) local_type_alias_count: usize,
    pub(crate) layout_only_names: std::collections::HashSet<String>,
}

pub(crate) fn resolve_import_path(from_file: &Path, spec: &str) -> PathBuf {
    let mut target = PathBuf::from(spec);
    if target.extension().is_none() {
        target.set_extension("wings");
    }
    let joined = if target.is_absolute() {
        target
    } else if let Some(parent) = from_file.parent() {
        parent.join(target)
    } else {
        target
    };
    normalize_path(&joined)
}

pub fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if normalized.file_name().is_some() {
                    normalized.pop();
                } else if !normalized.has_root() {
                    normalized.push(component);
                }
            }
            other => normalized.push(other),
        }
    }
    normalized
}

pub fn read_source_bounded(path: &Path) -> Result<String, String> {
    if !path.metadata().map_err(|err| err.to_string())?.is_file() {
        return Err("expected a regular source file".into());
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(|err| err.to_string())?
        .take((MAX_SOURCE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(error) => {
            let utf8 = error.utf8_error();
            let mut bytes = error.into_bytes();
            if bytes.len() > MAX_SOURCE_BYTES && utf8.error_len().is_none() {
                bytes.truncate(utf8.valid_up_to());
                while bytes.len() <= MAX_SOURCE_BYTES {
                    bytes.push(b' ');
                }
                return String::from_utf8(bytes).map_err(|err| err.to_string());
            }
            Err(utf8.to_string())
        }
    }
}
