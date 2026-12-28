//! Canonical JSON codec shared by the managed heap operations.
//!
//! A managed `json` value is the canonical text form of the document stored in
//! an immutable string-layout heap allocation. Canonicalization validates the
//! input strictly, decodes and minimally re-escapes strings, re-renders numbers
//! (integer lexemes round-trip as `int` when they fit `i64`, everything else is
//! an IEEE-754 double), strips insignificant whitespace, and keeps the first
//! occurrence of duplicate object keys. Numbers outside the finite f64 range
//! are rejected since the language has no wider numeric type.

use super::format::format_f64;
use super::json_index::{JsonWork, ObjectKeys};

pub(crate) const MAX_JSON_DEPTH: usize = 32;
pub(crate) const MAX_JSON_BYTES: usize = 65536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum JsonKind {
    Null,
    Bool,
    Int,
    Float,
    Str,
    Arr,
    Obj,
}

pub(crate) fn kind(text: &[u8]) -> JsonKind {
    match text.first().copied().unwrap_or(b'n') {
        b'n' => JsonKind::Null,
        b't' | b'f' => JsonKind::Bool,
        b'"' => JsonKind::Str,
        b'[' => JsonKind::Arr,
        b'{' => JsonKind::Obj,
        _ => {
            if text.iter().any(|ch| matches!(ch, b'.' | b'e' | b'E')) {
                JsonKind::Float
            } else {
                JsonKind::Int
            }
        }
    }
}

pub(super) struct Parser<'a, 'ctx> {
    input: &'a [u8],
    pos: usize,
    out: Vec<u8>,
    depth: usize,
    next_poll: usize,
    work: &'a mut JsonWork<'ctx>,
}

impl<'a, 'ctx> Parser<'a, 'ctx> {
    pub(super) fn new(input: &'a [u8], work: &'a mut JsonWork<'ctx>) -> Self {
        Self {
            input,
            pos: 0,
            out: Vec::new(),
            depth: 0,
            next_poll: 0,
            work,
        }
    }

    #[inline]
    fn poll(&mut self) -> Result<(), ()> {
        if self.pos >= self.next_poll {
            self.work.checkpoint()?;
            self.next_poll = self.pos + 256;
        }
        Ok(())
    }

    fn ws(&mut self) -> Result<(), ()> {
        self.poll()?;
        while self
            .input
            .get(self.pos)
            .is_some_and(|ch| matches!(ch, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.pos += 1;
            self.poll()?;
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.input.get(self.pos).copied()
    }

    fn expect(&mut self, byte: u8) -> Result<(), ()> {
        if self.peek() == Some(byte) {
            self.pos += 1;
            Ok(())
        } else {
            Err(())
        }
    }

    fn enter(&mut self) -> Result<(), ()> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return Err(());
        }
        Ok(())
    }

    fn value(&mut self) -> Result<(), ()> {
        self.ws()?;
        match self.peek().ok_or(())? {
            b'n' => self.literal(b"null"),
            b't' => self.literal(b"true"),
            b'f' => self.literal(b"false"),
            b'"' => self.canonicalize_string(),
            b'[' => {
                self.enter()?;
                self.pos += 1;
                self.out.push(b'[');
                self.ws()?;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    self.out.push(b']');
                    self.depth -= 1;
                    return Ok(());
                }
                loop {
                    self.value()?;
                    self.ws()?;
                    match self.peek().ok_or(())? {
                        b',' => {
                            self.pos += 1;
                            self.out.push(b',');
                        }
                        b']' => {
                            self.pos += 1;
                            self.out.push(b']');
                            self.depth -= 1;
                            return Ok(());
                        }
                        _ => return Err(()),
                    }
                }
            }
            b'{' => {
                self.enter()?;
                self.pos += 1;
                self.out.push(b'{');
                self.ws()?;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    self.out.push(b'}');
                    self.depth -= 1;
                    return Ok(());
                }
                let mut keys = ObjectKeys::default();
                let mut first = true;
                loop {
                    let before = self.out.len();
                    if !first {
                        self.out.push(b',');
                    }
                    first = false;
                    self.ws()?;
                    if self.peek() != Some(b'"') {
                        return Err(());
                    }
                    let start = self.out.len();
                    self.canonicalize_string()?;
                    self.ws()?;
                    self.expect(b':')?;
                    if keys.insert(&self.out, start, self.work)? {
                        self.out.push(b':');
                        self.value()?;
                    } else {
                        self.value()?;
                        self.out.truncate(before);
                    }
                    self.ws()?;
                    match self.peek().ok_or(())? {
                        b',' => {
                            self.pos += 1;
                        }
                        b'}' => {
                            self.pos += 1;
                            self.out.push(b'}');
                            self.depth -= 1;
                            return Ok(());
                        }
                        _ => return Err(()),
                    }
                }
            }
            _ => self.number(),
        }
    }

    fn literal(&mut self, text: &[u8]) -> Result<(), ()> {
        if self.input.len() >= self.pos + text.len()
            && &self.input[self.pos..self.pos + text.len()] == text
        {
            self.pos += text.len();
            self.out.extend_from_slice(text);
            Ok(())
        } else {
            Err(())
        }
    }

    /// Parses a string literal and returns the decoded raw bytes.
    pub(crate) fn at_end(&self) -> bool {
        self.pos == self.input.len()
    }

    /// Validates and canonicalizes a JSON string literal directly into `self.out`
    /// without allocating an intermediate buffer. Unescaped runs are validated
    /// and copied in bulk chunks while preserving UTF-8 validation, escape and
    /// surrogate-pair handling, and checkpoint polling.
    fn canonicalize_string(&mut self) -> Result<(), ()> {
        self.expect(b'"')?;
        self.out.push(b'"');
        let input = self.input;
        let len = input.len();
        loop {
            self.poll()?;
            let chunk_limit = self.next_poll.min(len);
            let seg_start = self.pos;
            let mut has_non_ascii = false;
            while self.pos < chunk_limit {
                let byte = input[self.pos];
                if byte >= 0x20 && byte != b'"' && byte != b'\\' {
                    if byte >= 0x80 {
                        has_non_ascii = true;
                    }
                    self.pos += 1;
                } else {
                    break;
                }
            }
            if has_non_ascii {
                // If we stopped at the chunk boundary inside a multi-byte UTF-8
                // sequence, extend past at most 3 continuation bytes so
                // `from_utf8` sees a complete code point without skipping polls.
                let mut extra = 0usize;
                while self.pos < len && extra < 3 && (input[self.pos] & 0xC0) == 0x80 {
                    self.pos += 1;
                    extra += 1;
                }
                if std::str::from_utf8(&input[seg_start..self.pos]).is_err() {
                    return Err(());
                }
            }
            if self.pos > seg_start {
                self.out.extend_from_slice(&input[seg_start..self.pos]);
            }
            if self.pos >= len {
                return Err(());
            }
            let byte = input[self.pos];
            if byte >= 0x20 && byte != b'"' && byte != b'\\' {
                // Hit chunk_limit; loop to poll and continue scanning.
                continue;
            }
            self.pos += 1;
            match byte {
                b'"' => {
                    self.out.push(b'"');
                    return Ok(());
                }
                b'\\' => {
                    let escape = self.peek().ok_or(())?;
                    self.pos += 1;
                    match escape {
                        b'"' => self.out.extend_from_slice(b"\\\""),
                        b'\\' => self.out.extend_from_slice(b"\\\\"),
                        b'/' => self.out.push(b'/'),
                        b'b' => self.out.extend_from_slice(b"\\b"),
                        b'f' => self.out.extend_from_slice(b"\\f"),
                        b'n' => self.out.extend_from_slice(b"\\n"),
                        b'r' => self.out.extend_from_slice(b"\\r"),
                        b't' => self.out.extend_from_slice(b"\\t"),
                        b'u' => {
                            let first = self.hex4()?;
                            let scalar = if (0xD800..0xDC00).contains(&first) {
                                if self.peek() == Some(b'\\') {
                                    self.pos += 1;
                                    if self.peek() == Some(b'u') {
                                        self.pos += 1;
                                        let second = self.hex4()?;
                                        if !(0xDC00..0xE000).contains(&second) {
                                            return Err(());
                                        }
                                        0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                                    } else {
                                        return Err(());
                                    }
                                } else {
                                    return Err(());
                                }
                            } else if (0xDC00..0xE000).contains(&first) {
                                return Err(());
                            } else {
                                first
                            };
                            let ch = char::from_u32(scalar).ok_or(())?;
                            let mut buf = [0u8; 4];
                            escape_chunk(&mut self.out, ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return Err(()),
                    }
                }
                _ => return Err(()),
            }
        }
    }

    pub(crate) fn string_literal(&mut self) -> Result<Vec<u8>, ()> {
        self.expect(b'"')?;
        let mut raw = Vec::new();
        loop {
            self.poll()?;
            let byte = self.peek().ok_or(())?;
            self.pos += 1;
            match byte {
                b'"' => return Ok(raw),
                b'\\' => {
                    let escape = self.peek().ok_or(())?;
                    self.pos += 1;
                    match escape {
                        b'"' => raw.push(b'"'),
                        b'\\' => raw.push(b'\\'),
                        b'/' => raw.push(b'/'),
                        b'b' => raw.push(8),
                        b'f' => raw.push(12),
                        b'n' => raw.push(b'\n'),
                        b'r' => raw.push(b'\r'),
                        b't' => raw.push(b'\t'),
                        b'u' => {
                            let first = self.hex4()?;
                            let scalar = if (0xD800..0xDC00).contains(&first) {
                                if self.peek() == Some(b'\\') {
                                    self.pos += 1;
                                    if self.peek() == Some(b'u') {
                                        self.pos += 1;
                                        let second = self.hex4()?;
                                        if !(0xDC00..0xE000).contains(&second) {
                                            return Err(());
                                        }
                                        0x10000 + ((first - 0xD800) << 10) + (second - 0xDC00)
                                    } else {
                                        return Err(());
                                    }
                                } else {
                                    return Err(());
                                }
                            } else if (0xDC00..0xE000).contains(&first) {
                                return Err(());
                            } else {
                                first
                            };
                            let ch = char::from_u32(scalar).ok_or(())?;
                            let mut buf = [0u8; 4];
                            raw.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return Err(()),
                    }
                }
                0x00..=0x1F => return Err(()),
                _ => {
                    // Validate UTF-8 structure for multibyte sequences.
                    let width = utf8_width(byte).ok_or(())?;
                    if width == 1 {
                        raw.push(byte);
                    } else {
                        let start = self.pos - 1;
                        let end = start + width;
                        if end > self.input.len() {
                            return Err(());
                        }
                        let seq = &self.input[start..end];
                        if std::str::from_utf8(seq).is_err() {
                            return Err(());
                        }
                        raw.extend_from_slice(seq);
                        self.pos = end;
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, ()> {
        let mut value = 0u32;
        for _ in 0..4 {
            let digit = match self.peek().ok_or(())? {
                ch @ b'0'..=b'9' => u32::from(ch - b'0'),
                ch @ b'a'..=b'f' => u32::from(ch - b'a') + 10,
                ch @ b'A'..=b'F' => u32::from(ch - b'A') + 10,
                _ => return Err(()),
            };
            value = value * 16 + digit;
            self.pos += 1;
        }
        Ok(value)
    }

    fn number(&mut self) -> Result<(), ()> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek().ok_or(())? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                    self.poll()?;
                    self.pos += 1;
                }
            }
            _ => return Err(()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                return Err(());
            }
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                self.poll()?;
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                return Err(());
            }
            while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
                self.poll()?;
                self.pos += 1;
            }
        }
        let lexeme = std::str::from_utf8(&self.input[start..self.pos]).map_err(|_| ())?;
        if !is_float && let Ok(value) = lexeme.parse::<i64>() {
            let mut buf = [0u8; 24];
            self.out
                .extend_from_slice(super::strings::format_i64_decimal(value, &mut buf));
            return Ok(());
        }
        let value: f64 = lexeme.parse().map_err(|_| ())?;
        if !value.is_finite() {
            return Err(());
        }
        let mut buf = [0u8; 40];
        self.out.extend_from_slice(format_f64(value, &mut buf));
        Ok(())
    }
}

fn utf8_width(first: u8) -> Option<usize> {
    match first {
        0x00..=0x7F => Some(1),
        0xC2..=0xDF => Some(2),
        0xE0..=0xEF => Some(3),
        0xF0..=0xF4 => Some(4),
        _ => None,
    }
}

/// Returns the exact canonical byte length produced by `escape_into`.
pub(super) fn escaped_len(raw: &[u8]) -> usize {
    let mut len = raw.len() + 2;
    for &byte in raw {
        match byte {
            b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => len += 1,
            0x00..=0x1F => len += 5,
            _ => {}
        }
    }
    len
}

/// Escapes raw bytes into a minimal JSON string literal appended to `out`.
pub(super) fn escape_into(
    out: &mut Vec<u8>,
    raw: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<(), ()> {
    out.push(b'"');
    for (index, chunk) in raw.chunks(256).enumerate() {
        if index != 0 {
            work.checkpoint()?;
        }
        escape_chunk(out, chunk);
    }
    out.push(b'"');
    Ok(())
}

fn escape_chunk(out: &mut Vec<u8>, raw: &[u8]) {
    let mut start = 0;
    for (i, &byte) in raw.iter().enumerate() {
        let escaped: Option<&[u8]> = match byte {
            b'"' => Some(b"\\\""),
            b'\\' => Some(b"\\\\"),
            b'\n' => Some(b"\\n"),
            b'\r' => Some(b"\\r"),
            b'\t' => Some(b"\\t"),
            8 => Some(b"\\b"),
            12 => Some(b"\\f"),
            0x00..=0x1F => None,
            _ => continue,
        };
        if i > start {
            out.extend_from_slice(&raw[start..i]);
        }
        if let Some(seq) = escaped {
            out.extend_from_slice(seq);
        } else {
            out.extend_from_slice(b"\\u00");
            out.push(b"0123456789abcdef"[usize::from(byte >> 4)]);
            out.push(b"0123456789abcdef"[usize::from(byte & 0xF)]);
        }
        start = i + 1;
    }
    if start < raw.len() {
        out.extend_from_slice(&raw[start..]);
    }
}

/// Validates and canonicalizes a JSON document. Returns `Err(())` for invalid
/// JSON, documents nested deeper than 32 levels, non-finite numbers, or output
/// beyond the 64 KiB string ceiling.
pub(super) fn canonicalize(input: &[u8], work: &mut JsonWork<'_>) -> Result<Vec<u8>, ()> {
    if input.len() > MAX_JSON_BYTES {
        return Err(());
    }
    let mut parser = Parser::new(input, work);
    parser.out = Vec::with_capacity(input.len());
    parser.value()?;
    parser.ws()?;
    if parser.pos != input.len() || parser.out.len() > MAX_JSON_BYTES {
        return Err(());
    }
    Ok(parser.out)
}
