//! Query and mutation helpers over canonical JSON text.
//!
//! Input documents are trusted canonical text produced by
//! [`super::json_codec::canonicalize`], so scans only track string literals
//! and bracket nesting without full validation.

#[cfg(test)]
use super::format::format_f64;
use super::json_codec::{
    JsonKind, MAX_JSON_BYTES, MAX_JSON_DEPTH, Parser, escape_into, kind, visit_decoded_string,
};
use super::json_index::{AccountedVec, JsonWork};
#[cfg(test)]
use super::strings::format_i64_decimal;

/// A subslice range of a canonical document.
pub(crate) type Span = (usize, usize);

fn slice(text: &[u8], span: Span) -> &[u8] {
    &text[span.0..span.1]
}

/// Scans one canonical value starting at `pos` and returns its end offset.
/// Input is trusted canonical text, so the scan only tracks strings and
/// bracket nesting.
fn value_end(text: &[u8], mut pos: usize, work: &mut JsonWork<'_>) -> Option<usize> {
    work.scan(pos)?;
    match *text.get(pos)? {
        b'"' => {
            pos += 1;
            while pos < text.len() {
                work.scan(pos)?;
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
                work.scan(pos)?;
                match text[pos] {
                    b'"' => {
                        pos = value_end(text, pos, work)?;
                        continue;
                    }
                    b'[' | b'{' => {
                        depth += 1;
                        if depth >= MAX_JSON_DEPTH {
                            return None;
                        }
                    }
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
                work.scan(pos)?;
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
    fn next_entry(&mut self, work: &mut JsonWork<'_>) -> Option<(Span, Span)> {
        loop {
            match self.text.get(self.pos)? {
                b']' | b'}' => return None,
                b',' => self.pos += 1,
                _ => break,
            }
        }
        if self.object {
            let key_start = self.pos;
            let key_end = value_end(self.text, self.pos, work)?;
            self.pos = key_end + 1; // skip ':'
            let value_start = self.pos;
            let value_end_pos = value_end(self.text, value_start, work)?;
            self.pos = value_end_pos;
            Some(((key_start, key_end), (value_start, value_end_pos)))
        } else {
            let start = self.pos;
            let end = value_end(self.text, start, work)?;
            self.pos = end;
            Some(((start, end), (start, end)))
        }
    }
}

pub(super) fn entry_count(text: &[u8], work: &mut JsonWork<'_>) -> usize {
    let mut entries = entries(text);
    let mut count = 0;
    while entries.next_entry(work).is_some() {
        count += 1;
    }
    count
}

/// Decodes a canonical string literal span (including quotes) into an accounted buffer.
pub(super) fn decode_string_accounted(
    literal: &[u8],
    work: &mut JsonWork<'_>,
) -> Option<AccountedVec<u8>> {
    let mut parser = Parser::new(literal, work);
    let raw = parser.string_literal_accounted().ok()?;
    (parser.at_end()).then_some(raw)
}

#[cfg(test)]
pub(super) fn decode_string(literal: &[u8], work: &mut JsonWork<'_>) -> Option<Vec<u8>> {
    decode_string_accounted(literal, work).map(AccountedVec::into_vec)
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
pub(super) fn object_get<'a>(
    text: &'a [u8],
    key: &[u8],
    work: &mut JsonWork<'_>,
) -> Option<&'a [u8]> {
    object_span(text, key, work).map(|span| slice(text, span))
}

fn object_span(text: &[u8], key: &[u8], work: &mut JsonWork<'_>) -> Option<Span> {
    if kind(text) != JsonKind::Obj {
        return None;
    }
    let mut entries = entries(text);
    while let Some((key_span, value_span)) = entries.next_entry(work) {
        if key_matches(slice(text, key_span), key, work) {
            return Some(value_span);
        }
    }
    None
}

fn key_matches(literal: &[u8], key: &[u8], work: &mut JsonWork<'_>) -> bool {
    let bytes = &literal[1..literal.len() - 1];
    if bytes.contains(&b'\\') {
        let mut matched = 0usize;
        let completed = visit_decoded_string(literal, work, |chunk| {
            let end = matched.saturating_add(chunk.len());
            if end > key.len() || &key[matched..end] != chunk {
                return false;
            }
            matched = end;
            true
        });
        return completed == Some(true) && matched == key.len();
    }
    if bytes.len() != key.len() {
        return false;
    }
    for (index, (left, right)) in bytes.chunks(256).zip(key.chunks(256)).enumerate() {
        if index != 0 && work.checkpoint().is_err() {
            return false;
        }
        if left != right {
            return false;
        }
    }
    true
}

pub(super) fn array_item<'a>(
    text: &'a [u8],
    index: usize,
    work: &mut JsonWork<'_>,
) -> Option<&'a [u8]> {
    array_from(text, index, &mut (0, 1), work)
}

pub(super) fn array_from<'a>(
    text: &'a [u8],
    index: usize,
    cursor: &mut (usize, usize),
    work: &mut JsonWork<'_>,
) -> Option<&'a [u8]> {
    if kind(text) != JsonKind::Arr {
        return None;
    }
    let mut entries = entries(text);
    let start = if cursor.0 <= index {
        entries.pos = cursor.1;
        cursor.0
    } else {
        0
    };
    for _ in start..index {
        entries.next_entry(work)?;
    }
    let (_, value_span) = entries.next_entry(work)?;
    *cursor = (index + 1, entries.pos);
    Some(slice(text, value_span))
}

#[derive(Default)]
pub(super) struct QueryCache {
    pub array: u64,
    pub cursor: (usize, usize),
    objects: [ObjectQuery; 2],
}

#[derive(Default)]
struct ObjectQuery {
    object: u64,
    scanned: u32,
    attempted: bool,
    fields: Option<Box<FieldIndex>>,
}

impl QueryCache {
    pub(super) fn lookup<'a>(
        &mut self,
        id: u64,
        text: &'a [u8],
        key: &[u8],
        account: &crate::ResourceAccount,
        work: &mut JsonWork<'_>,
    ) -> Option<&'a [u8]> {
        if self.objects[0].object != id {
            self.objects.swap(0, 1);
            if self.objects[0].object != id {
                self.objects[0] = ObjectQuery {
                    object: id,
                    ..Default::default()
                };
            }
        }
        let entry = &mut self.objects[0];
        if !entry.attempted && entry.scanned as usize >= text.len().div_ceil(2) {
            entry.attempted = true;
            entry.fields = FieldIndex::build(text, account, work);
        }
        if let Some(index) = &entry.fields {
            return index.get(text, key, work);
        }
        let span = object_span(text, key, work);
        entry.scanned = entry
            .scanned
            .saturating_add(span.map_or(text.len(), |range| range.1) as u32);
        span.map(|range| slice(text, range))
    }
}

#[derive(Default, Clone, Copy)]
struct Field {
    key: u32,
    value: u32,
    end: u32,
}

pub(super) struct FieldIndex {
    fields: Vec<Field>,
    hash: std::hash::RandomState,
    _charge: crate::Reservation,
}

impl FieldIndex {
    fn slot(&self, key: &[u8]) -> usize {
        use std::hash::{BuildHasher, Hasher};
        let mut hasher = self.hash.build_hasher();
        hasher.write(key);
        hasher.finish() as usize & (self.fields.len() - 1)
    }

    fn slot_literal(&self, literal: &[u8], work: &mut JsonWork<'_>) -> Option<usize> {
        use std::hash::{BuildHasher, Hasher};
        let inner = &literal[1..literal.len() - 1];
        if !inner.contains(&b'\\') {
            return Some(self.slot(inner));
        }
        let mut hasher = self.hash.build_hasher();
        let completed = visit_decoded_string(literal, work, |chunk| {
            hasher.write(chunk);
            true
        })?;
        completed.then_some(hasher.finish() as usize & (self.fields.len() - 1))
    }

    pub fn build(
        text: &[u8],
        account: &crate::ResourceAccount,
        work: &mut JsonWork<'_>,
    ) -> Option<Box<Self>> {
        let count = entry_count(text, work);
        if count < 8 {
            return None;
        }
        let capacity = (2 * count).next_power_of_two();
        let charge = account
            .reserve_bytes((size_of::<Self>() + capacity * size_of::<Field>()) as u64)
            .ok()?;
        let mut fields = Vec::new();
        fields.try_reserve_exact(capacity).ok()?;
        for _ in 0..capacity.div_ceil(64) {
            work.checkpoint().ok()?;
            fields.resize((fields.len() + 64).min(capacity), Field::default());
        }
        let mut table = Box::new(Self {
            fields,
            hash: std::hash::RandomState::new(),
            _charge: charge,
        });
        let mut iter = entries(text);
        for _ in 0..count {
            work.checkpoint().ok()?;
            let (key, value) = iter.next_entry(work)?;
            let literal = slice(text, key);
            let mut slot = table.slot_literal(literal, work)?;
            while table.fields[slot].key != 0 {
                work.checkpoint().ok()?;
                slot = (slot + 1) & (capacity - 1);
            }
            table.fields[slot] = Field {
                key: key.0.try_into().ok()?,
                value: value.0.try_into().ok()?,
                end: value.1.try_into().ok()?,
            };
        }
        Some(table)
    }

    pub fn get<'a>(&self, text: &'a [u8], key: &[u8], work: &mut JsonWork<'_>) -> Option<&'a [u8]> {
        let mut slot = self.slot(key);
        loop {
            work.checkpoint().ok()?;
            let field = self.fields[slot];
            if field.key == 0 {
                return None;
            }
            let start = field.value as usize;
            if key_matches(&text[field.key as usize..start - 1], key, work) {
                return Some(&text[start..field.end as usize]);
            }
            slot = (slot + 1) & (self.fields.len() - 1);
        }
    }
}

/// Object key spans in insertion order stored in an accounted vector; empty for non-objects.
pub(super) fn key_spans(
    text: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<AccountedVec<(u32, u32)>, ()> {
    let mut out = AccountedVec::new();
    if kind(text) != JsonKind::Obj {
        return Ok(out);
    }
    let mut entries = entries(text);
    while let Some((key_span, _)) = entries.next_entry(work) {
        out.push((key_span.0 as u32, key_span.1 as u32), MAX_JSON_BYTES, work)?;
    }
    Ok(out)
}

/// Decoded object keys in insertion order; empty for non-objects.
#[cfg(test)]
pub(super) fn keys(text: &[u8], work: &mut JsonWork<'_>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    if kind(text) != JsonKind::Obj {
        return out;
    }
    let mut entries = entries(text);
    while let Some((key_span, _)) = entries.next_entry(work) {
        if let Some(key) = decode_string(slice(text, key_span), work) {
            out.push(key);
        }
    }
    out
}

pub(super) enum ObjectSetPlan {
    Replace {
        start: usize,
        end: usize,
        total_len: usize,
    },
    Append {
        escaped_key_len: usize,
        total_len: usize,
    },
}

impl ObjectSetPlan {
    pub(super) fn total_len(&self) -> usize {
        match *self {
            Self::Replace { total_len, .. } | Self::Append { total_len, .. } => total_len,
        }
    }
}

pub(super) fn plan_object_set(
    text: &[u8],
    key: &[u8],
    value: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<ObjectSetPlan, ()> {
    if kind(text) != JsonKind::Obj {
        return Err(());
    }
    check_child(value, work)?;
    let mut entries = entries(text);
    while let Some((key_span, (start, end))) = entries.next_entry(work) {
        if key_matches(slice(text, key_span), key, work) {
            let total_len = start
                .checked_add(value.len())
                .and_then(|n| n.checked_add(text.len() - end))
                .filter(|&n| n <= MAX_JSON_BYTES)
                .ok_or(())?;
            return Ok(ObjectSetPlan::Replace {
                start,
                end,
                total_len,
            });
        }
    }
    let escaped_key_len = super::json_codec::escaped_len(key);
    let sep = usize::from(text.len() > 2);
    let total_len = text
        .len()
        .checked_add(sep)
        .and_then(|n| n.checked_add(escaped_key_len))
        .and_then(|n| n.checked_add(1))
        .and_then(|n| n.checked_add(value.len()))
        .filter(|&n| n <= MAX_JSON_BYTES)
        .ok_or(())?;
    Ok(ObjectSetPlan::Append {
        escaped_key_len,
        total_len,
    })
}

pub(super) fn write_object_set_into(
    out: &mut Vec<u8>,
    text: &[u8],
    key: &[u8],
    value: &[u8],
    plan: &ObjectSetPlan,
    work: &mut JsonWork<'_>,
) -> Result<(), ()> {
    match *plan {
        ObjectSetPlan::Replace { start, end, .. } => {
            append(out, &text[..start], work)?;
            append(out, value, work)?;
            append(out, &text[end..], work)
        }
        ObjectSetPlan::Append { .. } => {
            append(out, &text[..text.len() - 1], work)?;
            if text.len() > 2 {
                out.push(b',');
            }
            escape_into(out, key, work)?;
            out.push(b':');
            append(out, value, work)?;
            append(out, b"}", work)
        }
    }
}

/// Rebuilds a canonical object with `key` inserted or replaced by the canonical
/// `value`. Returns `Err(())` for non-objects or output over the size ceiling.
#[cfg(test)]
pub(super) fn object_set(
    text: &[u8],
    key: &[u8],
    value: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<Vec<u8>, ()> {
    let plan = plan_object_set(text, key, value, work)?;
    let mut out = Vec::with_capacity(plan.total_len());
    write_object_set_into(&mut out, text, key, value, &plan, work)?;
    Ok(out)
}

pub(super) fn check_child(bytes: &[u8], work: &mut JsonWork<'_>) -> Result<(), ()> {
    if bytes.len() >= 2 * MAX_JSON_DEPTH
        && matches!(bytes.first(), Some(b'[' | b'{'))
        && value_end(bytes, 0, work) != Some(bytes.len())
    {
        return Err(());
    }
    Ok(())
}

pub(super) fn append(out: &mut Vec<u8>, bytes: &[u8], work: &mut JsonWork<'_>) -> Result<(), ()> {
    if out.len() + bytes.len() > MAX_JSON_BYTES {
        return Err(());
    }
    for chunk in bytes.chunks(256) {
        work.checkpoint()?;
        out.extend_from_slice(chunk);
    }
    Ok(())
}

pub(super) fn plan_array_push(
    text: &[u8],
    value: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<usize, ()> {
    if kind(text) != JsonKind::Arr {
        return Err(());
    }
    check_child(value, work)?;
    let sep = usize::from(text.len() > 2);
    text.len()
        .checked_add(sep)
        .and_then(|n| n.checked_add(value.len()))
        .filter(|&n| n <= MAX_JSON_BYTES)
        .ok_or(())
}

pub(super) fn write_array_push_into(
    out: &mut Vec<u8>,
    text: &[u8],
    value: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<(), ()> {
    append(out, &text[..text.len() - 1], work)?;
    if text.len() > 2 {
        out.push(b',');
    }
    append(out, value, work)?;
    append(out, b"]", work)
}

/// Rebuilds a canonical array with `value` appended.
#[cfg(test)]
pub(super) fn array_push(
    text: &[u8],
    value: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<Vec<u8>, ()> {
    let total_len = plan_array_push(text, value, work)?;
    let mut out = Vec::with_capacity(total_len);
    write_array_push_into(&mut out, text, value, work)?;
    Ok(out)
}

/// Renders an integer lexeme canonically (used by the `json::int` constructor).
#[cfg(test)]
pub(crate) fn render_int(value: i64) -> Vec<u8> {
    let mut buf = [0u8; 24];
    format_i64_decimal(value, &mut buf).to_vec()
}

/// Renders a finite float canonically; non-finite inputs have no JSON form.
#[cfg(test)]
pub(crate) fn render_float(value: f64) -> Result<Vec<u8>, ()> {
    if !value.is_finite() {
        return Err(());
    }
    let mut buf = [0u8; 40];
    Ok(format_f64(value, &mut buf).to_vec())
}
