//! Query and mutation helpers over canonical JSON text.
//!
//! Input documents are trusted canonical text produced by
//! [`super::json_codec::canonicalize`], so scans only track string literals
//! and bracket nesting without full validation.

use super::format::format_f64;
use super::json_codec::{JsonKind, MAX_JSON_BYTES, Parser, escape_into, kind};
use super::strings::format_i64_decimal;

/// A subslice range of a canonical document.
pub(crate) type Span = (usize, usize);

fn slice(text: &[u8], span: Span) -> &[u8] {
    &text[span.0..span.1]
}

/// Scans one canonical value starting at `pos` and returns its end offset.
/// Input is trusted canonical text, so the scan only tracks strings and
/// bracket nesting.
fn value_end(text: &[u8], mut pos: usize) -> Option<usize> {
    match *text.get(pos)? {
        b'"' => {
            pos += 1;
            while pos < text.len() {
                match text[pos] {
                    b'\\' => pos += 2,
                    b'"' => return Some(pos + 1),
                    _ => pos += 1,
                }
            }
            None
        }
        b'[' | b'{' => {
            let close = if text[pos] == b'[' { b']' } else { b'}' };
            // Canonical documents nest brackets correctly, but `value_end`
            // must still pair the opening bracket with its own closer even
            // when the other container kind appears inside.
            let mut depth = 0usize;
            while pos < text.len() {
                match text[pos] {
                    b'"' => {
                        pos = value_end(text, pos)?;
                        continue;
                    }
                    b'[' | b'{' => depth += 1,
                    b']' | b'}' => {
                        depth = depth.checked_sub(1)?;
                        if depth == 0 {
                            return if text[pos] == close {
                                Some(pos + 1)
                            } else {
                                None
                            };
                        }
                    }
                    _ => {}
                }
                pos += 1;
            }
            None
        }
        _ => {
            while pos < text.len() && !matches!(text[pos], b',' | b']' | b'}') {
                pos += 1;
            }
            Some(pos)
        }
    }
}

/// Iterates the element spans of a canonical array, or the key-span/value-span
/// pairs of a canonical object. Non-container inputs yield no items.
pub(crate) struct Entries<'a> {
    text: &'a [u8],
    pos: usize,
    object: bool,
}

pub(crate) fn entries(text: &[u8]) -> Entries<'_> {
    let (pos, object) = match text.first() {
        Some(b'[') => (1, false),
        Some(b'{') => (1, true),
        _ => (text.len(), false),
    };
    Entries { text, pos, object }
}

impl<'a> Entries<'a> {
    /// Returns the next `(key, value)` span pair for objects (key span includes
    /// the quotes) or `(value, value)` for arrays.
    pub(crate) fn next_entry(&mut self) -> Option<(Span, Span)> {
        loop {
            match self.text.get(self.pos)? {
                b']' | b'}' => return None,
                b',' => self.pos += 1,
                _ => break,
            }
        }
        if self.object {
            let key_start = self.pos;
            let key_end = value_end(self.text, self.pos)?;
            self.pos = key_end + 1; // skip ':'
            let value_start = self.pos;
            let value_end_pos = value_end(self.text, value_start)?;
            self.pos = value_end_pos;
            Some(((key_start, key_end), (value_start, value_end_pos)))
        } else {
            let start = self.pos;
            let end = value_end(self.text, start)?;
            self.pos = end;
            Some(((start, end), (start, end)))
        }
    }
}

pub(crate) fn entry_count(text: &[u8]) -> usize {
    let mut entries = entries(text);
    let mut count = 0;
    while entries.next_entry().is_some() {
        count += 1;
    }
    count
}

/// Decodes a canonical string literal span (including quotes) into raw bytes.
pub(crate) fn decode_string(literal: &[u8]) -> Option<Vec<u8>> {
    let mut parser = Parser::new(literal);
    let raw = parser.string_literal().ok()?;
    (parser.at_end()).then_some(raw)
}

pub(crate) fn as_bool(text: &[u8]) -> Option<bool> {
    match text {
        b"true" => Some(true),
        b"false" => Some(false),
        _ => None,
    }
}

pub(crate) fn as_int(text: &[u8]) -> Option<i64> {
    if kind(text) != JsonKind::Int {
        return None;
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

pub(crate) fn as_float(text: &[u8]) -> Option<f64> {
    match kind(text) {
        JsonKind::Int | JsonKind::Float => std::str::from_utf8(text).ok()?.parse().ok(),
        _ => None,
    }
}

/// Looks up `key` (raw unescaped bytes) in a canonical object, returning the
/// value subslice when present.
pub(crate) fn object_get<'a>(text: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    if kind(text) != JsonKind::Obj {
        return None;
    }
    let mut entries = entries(text);
    while let Some((key_span, value_span)) = entries.next_entry() {
        if decode_string(slice(text, key_span)).as_deref() == Some(key) {
            return Some(slice(text, value_span));
        }
    }
    None
}

pub(crate) fn array_item(text: &[u8], index: usize) -> Option<&[u8]> {
    if kind(text) != JsonKind::Arr {
        return None;
    }
    let mut entries = entries(text);
    for _ in 0..index {
        entries.next_entry()?;
    }
    let (_, value_span) = entries.next_entry()?;
    Some(slice(text, value_span))
}

/// Decoded object keys in insertion order; empty for non-objects.
pub(crate) fn keys(text: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if kind(text) != JsonKind::Obj {
        return out;
    }
    let mut entries = entries(text);
    while let Some((key_span, _)) = entries.next_entry() {
        if let Some(key) = decode_string(slice(text, key_span)) {
            out.push(key);
        }
    }
    out
}

/// Rebuilds a canonical object with `key` inserted or replaced by the canonical
/// `value`. Returns `Err(())` for non-objects or output over the size ceiling.
pub(crate) fn object_set(text: &[u8], key: &[u8], value: &[u8]) -> Result<Vec<u8>, ()> {
    if kind(text) != JsonKind::Obj {
        return Err(());
    }
    let mut out = Vec::with_capacity(text.len() + key.len() + value.len() + 8);
    out.push(b'{');
    let mut entries = entries(text);
    let mut first = true;
    let mut written = false;
    while let Some((key_span, value_span)) = entries.next_entry() {
        let existing = decode_string(slice(text, key_span)).ok_or(())?;
        if !first {
            out.push(b',');
        }
        first = false;
        if existing == key && !written {
            escape_into(&mut out, key);
            out.push(b':');
            out.extend_from_slice(value);
            written = true;
        } else {
            out.extend_from_slice(slice(text, key_span));
            out.push(b':');
            out.extend_from_slice(slice(text, value_span));
        }
    }
    if !written {
        if !first {
            out.push(b',');
        }
        escape_into(&mut out, key);
        out.push(b':');
        out.extend_from_slice(value);
    }
    out.push(b'}');
    if out.len() > MAX_JSON_BYTES {
        return Err(());
    }
    Ok(out)
}

/// Rebuilds a canonical array with `value` appended.
pub(crate) fn array_push(text: &[u8], value: &[u8]) -> Result<Vec<u8>, ()> {
    if kind(text) != JsonKind::Arr {
        return Err(());
    }
    let mut out = Vec::with_capacity(text.len() + value.len() + 2);
    out.extend_from_slice(&text[..text.len() - 1]);
    if text.len() > 2 {
        out.push(b',');
    }
    out.extend_from_slice(value);
    out.push(b']');
    if out.len() > MAX_JSON_BYTES {
        return Err(());
    }
    Ok(out)
}

/// Renders an integer lexeme canonically (used by the `json::int` constructor).
pub(crate) fn render_int(value: i64) -> Vec<u8> {
    let mut buf = [0u8; 24];
    format_i64_decimal(value, &mut buf).to_vec()
}

/// Renders a finite float canonically; non-finite inputs have no JSON form.
pub(crate) fn render_float(value: f64) -> Result<Vec<u8>, ()> {
    if !value.is_finite() {
        return Err(());
    }
    let mut buf = [0u8; 40];
    Ok(format_f64(value, &mut buf).to_vec())
}
