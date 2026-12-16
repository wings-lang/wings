use std::collections::BTreeMap;
use std::env;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use flate2::bufread::GzDecoder;
use sha2::{Digest, Sha256};

use super::{MANIFEST, Manifest};

pub const MAX_COMPRESSED: usize = 8 << 20;
const MAX_EXPANDED: usize = 32 << 20;
const MAX_ENTRIES: usize = 4096;

pub fn endpoint(url: &str) -> Result<String, String> {
    let invalid = "expected https://github.com/<owner>/<repo>/archive/<40-hex-commit>.tar.gz";
    let path = url
        .strip_prefix("https://github.com/")
        .and_then(|path| path.strip_suffix(".tar.gz"))
        .ok_or(invalid)?;
    let mut parts = path.split('/');
    let owner = parts.next().ok_or(invalid)?;
    let repo = parts.next().ok_or(invalid)?;
    let valid = |value: &str| {
        !matches!(value, "" | "." | "..")
            && value.len() <= 100
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    };
    if !valid(owner) || !valid(repo) || parts.next() != Some("archive") {
        return Err(invalid.into());
    }
    let commit = parts.next().ok_or(invalid)?;
    if parts.next().is_some()
        || commit.len() != 40
        || !commit.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(invalid.into());
    }
    Ok(format!(
        "https://codeload.github.com/{owner}/{repo}/tar.gz/{commit}"
    ))
}

pub fn hash(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

pub fn digest(hash: &str) -> Result<&str, String> {
    hash.strip_prefix("sha256:")
        .filter(|hex| {
            hex.len() == 64
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        })
        .ok_or_else(|| "expected sha256: followed by 64 lowercase hex digits".into())
}

pub fn cache() -> Result<PathBuf, String> {
    if let Some(directory) = env::var_os("WINGS_CACHE_DIR").filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(directory).join("packages/sha256"));
    }
    let directory = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .ok_or("set WINGS_CACHE_DIR to use the global cache")?;
    Ok(directory.join("wings/packages/sha256"))
}

pub fn read(directory: &Path, expected: &str) -> Result<Option<Vec<u8>>, String> {
    let path = directory.join(format!("{}.tar.gz", digest(expected)?));
    let failure = |error: io::Error| format!("{}: {error}", path.display());
    match path.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(failure(err)),
        Ok(meta) if !meta.is_file() => {
            return Err(format!("{}: expected regular archive", path.display()));
        }
        _ => {}
    }
    let mut bytes = Vec::new();
    File::open(&path)
        .map_err(failure)?
        .take(MAX_COMPRESSED as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(failure)?;
    if bytes.len() > MAX_COMPRESSED {
        return Err(format!(
            "{}: compressed archive exceeds 8 MiB",
            path.display()
        ));
    }
    if hash(&bytes) != expected {
        return Err(format!(
            "{}: digest mismatch, expected {expected}",
            path.display()
        ));
    }
    Ok(Some(bytes))
}

pub fn cached(root: &Path, hash: &str, frozen: bool) -> Result<Option<Vec<u8>>, String> {
    let vendor = root.join("vendor");
    let archives = vendor.join("sha256");
    for path in [&vendor, &archives] {
        if fs::symlink_metadata(path).is_ok_and(|meta| !meta.is_dir()) {
            return Err(format!("{}: expected regular directory", path.display()));
        }
    }
    let bytes = read(&archives, hash)?;
    if bytes.is_some() || frozen {
        Ok(bytes)
    } else {
        read(&cache()?, hash)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Archive {
    pub hash: String,
    pub files: BTreeMap<PathBuf, Vec<u8>>,
}

#[derive(Default)]
pub(super) struct Budget {
    compressed: usize,
    expanded: usize,
}

impl Budget {
    pub fn decode(&mut self, bytes: &[u8], expected: &str) -> Result<(Archive, Manifest), String> {
        if bytes.len() > MAX_COMPRESSED {
            return Err("compressed archive exceeds 8 MiB".into());
        }
        self.compressed += bytes.len();
        if self.compressed > 64 << 20 {
            return Err(format!(
                "compressed package graph exceeds 64 MiB ({} bytes)",
                self.compressed
            ));
        }
        if hash(bytes) != expected {
            return Err(format!("digest mismatch, expected {expected}"));
        }
        let mut decoder = GzDecoder::new(bytes);
        let mut data = Vec::new();
        let limit = MAX_EXPANDED.min((128 << 20) - self.expanded);
        decoder
            .by_ref()
            .take(limit as u64 + 1)
            .read_to_end(&mut data)
            .map_err(|err| format!("gzip: {err}"))?;
        self.expanded += data.len();
        if self.expanded > 128 << 20 {
            return Err(format!(
                "expanded package graph exceeds 128 MiB ({} bytes)",
                self.expanded
            ));
        }
        if data.len() > MAX_EXPANDED {
            return Err("expanded archive exceeds 32 MiB".into());
        }
        if !decoder.into_inner().is_empty() || data.len() % 512 != 0 || !data.ends_with(&[0; 1024])
        {
            return Err("truncated archive or trailing gzip data".into());
        }
        let files = unpack(&data).map_err(|err| format!("tar: {err}"))?;
        let manifest = Manifest::parse(
            files
                .get(Path::new(MANIFEST))
                .ok_or("missing root wings.json")?,
        )
        .map_err(|err| format!("{MANIFEST}: {err}"))?;
        Ok((
            Archive {
                hash: expected.into(),
                files,
            },
            manifest,
        ))
    }
}

fn unpack(data: &[u8]) -> io::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut archive = tar::Archive::new(data);
    let mut files = BTreeMap::new();
    let mut seen = BTreeMap::new();
    let mut root = None;
    let mut end = 0;
    for (index, item) in archive.entries()?.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(io::Error::other("archive exceeds 4096 entries"));
        }
        let entry = item?;
        let kind = entry.header().entry_type();
        if entry.size() > data.len() as u64 {
            return Err(io::Error::other("invalid entry size"));
        }
        let start = entry.raw_file_position() as usize;
        let size = entry.size() as usize;
        end = start + size.next_multiple_of(512);
        if end > data.len() - 1024 {
            return Err(io::Error::other("truncated entry"));
        }
        if index == 0 && kind.is_pax_global_extensions() {
            continue;
        }
        let raw = entry.path_bytes();
        let path = std::str::from_utf8(&raw).map_err(io::Error::other)?;
        if !kind.is_file() && !kind.is_dir() || kind.is_dir() && size != 0 {
            return Err(io::Error::other(format!("unsupported entry: {path}")));
        }
        let path = if kind.is_dir() {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        if path.len() > 4096
            || path.contains(['\\', ':'])
            || path.chars().any(char::is_control)
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(io::Error::other(format!("invalid path: {path}")));
        }
        let (top, relative) = path.split_once('/').unwrap_or((path, ""));
        if root.get_or_insert_with(|| top.to_owned()) != top
            || relative.is_empty() && !kind.is_dir()
        {
            return Err(io::Error::other("expected one top-level directory"));
        }
        let key = path.to_lowercase();
        if seen.insert(key, (path.to_owned(), kind.is_dir())).is_some() {
            return Err(io::Error::other(format!("duplicate path: {path}")));
        }
        let relative = Path::new(relative);
        if kind.is_file()
            && (relative.file_name().is_some_and(|name| name == MANIFEST)
                || relative.extension().is_some_and(|ext| ext == "wings"))
        {
            files.insert(relative.to_owned(), data[start..start + size].to_vec());
        }
    }
    if data[end..].iter().any(|byte| *byte != 0) {
        return Err(io::Error::other("trailing tar data"));
    }
    let mut previous = "";
    for (path, _) in seen.values() {
        let mut prefix = 0;
        for (part, prior) in path.split('/').zip(previous.split('/')) {
            if part == prior {
                prefix += part.len() + 1;
            } else if part.to_lowercase() == prior.to_lowercase() {
                return Err(io::Error::other(format!("case conflict: {path}")));
            } else {
                break;
            }
        }
        if prefix > previous.len()
            && seen
                .get(&previous.to_lowercase())
                .is_some_and(|(_, directory)| !directory)
        {
            return Err(io::Error::other(format!("file used as directory: {path}")));
        }
        previous = path;
    }
    Ok(files)
}
