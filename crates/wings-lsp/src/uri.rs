use std::fmt::Write;
use std::path::{Path, PathBuf};
use wings_sema::project::normalize_path;

pub(super) fn path(uri: &str) -> PathBuf {
    local_path(uri).unwrap_or_else(|| PathBuf::from(format!("untitled:{uri}")))
}

fn local_path(uri: &str) -> Option<PathBuf> {
    let raw = uri.strip_prefix("file://")?;
    let raw = raw
        .strip_prefix("localhost/")
        .or_else(|| raw.strip_prefix('/'))?;
    if raw.contains(['?', '#']) || raw.starts_with('/') {
        return None;
    }
    let mut bytes = raw.bytes();
    let mut decoded = vec![b'/'];
    while let Some(byte) = bytes.next() {
        let value = if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            (high * 16 + low) as u8
        } else {
            byte
        };
        if value == 0 {
            return None;
        }
        decoded.push(value);
    }
    Some(normalize_path(Path::new(&String::from_utf8(decoded).ok()?)))
}

pub(super) fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.to_string_lossy().bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            uri.push(char::from(byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}
