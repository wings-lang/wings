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
use super::json_index::{AccountedVec, JsonWork, ObjectKeys, escape_single_utf8};
pub(super) use super::json_index::{escape_into, escaped_len};

pub(crate) const MAX_JSON_DEPTH: usize = 32;
pub(crate) const MAX_JSON_BYTES: usize = 4 << 20;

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
    out: AccountedVec<u8>,
    depth: usize,
    next_poll: usize,
    work: &'a mut JsonWork<'ctx>,
}

impl<'a, 'ctx> Parser<'a, 'ctx> {
    pub(super) fn new(input: &'a [u8], work: &'a mut JsonWork<'ctx>) -> Self {
        Self {
            input,
            pos: 0,
            out: AccountedVec::new(),
            depth: 0,
            next_poll: 0,
            work,
        }
    }

    #[inline]
    fn push_out(&mut self, byte: u8) -> Result<(), ()> {
        self.out.push(byte, MAX_JSON_BYTES, self.work)
    }

    #[inline]
    fn extend_out(&mut self, bytes: &[u8]) -> Result<(), ()> {
        self.out.extend_from_slice(bytes, MAX_JSON_BYTES, self.work)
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
                self.push_out(b'[')?;
                self.ws()?;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    self.push_out(b']')?;
                    self.depth -= 1;
                    return Ok(());
                }
                loop {
                    self.value()?;
                    self.ws()?;
                    match self.peek().ok_or(())? {
                        b',' => {
                            self.pos += 1;
                            self.push_out(b',')?;
                        }
                        b']' => {
                            self.pos += 1;
                            self.push_out(b']')?;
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
                self.push_out(b'{')?;
                self.ws()?;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    self.push_out(b'}')?;
                    self.depth -= 1;
                    return Ok(());
                }
                let mut keys = ObjectKeys::default();
                let mut first = true;
                loop {
                    let before = self.out.len();
                    if !first {
                        self.push_out(b',')?;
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
                    if keys.insert(self.out.as_slice(), start, self.work)? {
                        self.push_out(b':')?;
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
                            self.push_out(b'}')?;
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
            self.extend_out(text)?;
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
        self.push_out(b'"')?;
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
                self.extend_out(&input[seg_start..self.pos])?;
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
                    self.push_out(b'"')?;
                    return Ok(());
                }
                b'\\' => {
                    let escape = self.peek().ok_or(())?;
                    self.pos += 1;
                    match escape {
                        b'"' => self.extend_out(b"\\\"")?,
                        b'\\' => self.extend_out(b"\\\\")?,
                        b'/' => self.push_out(b'/')?,
                        b'b' => self.extend_out(b"\\b")?,
                        b'f' => self.extend_out(b"\\f")?,
                        b'n' => self.extend_out(b"\\n")?,
                        b'r' => self.extend_out(b"\\r")?,
                        b't' => self.extend_out(b"\\t")?,
                        b'u' => {
                            let ch = self.decode_unicode_escape()?;
                            let mut buf = [0u8; 4];
                            let mut escaped = [0u8; 6];
                            let raw = ch.encode_utf8(&mut buf).as_bytes();
                            let out = escape_single_utf8(raw, &mut escaped);
                            self.extend_out(out)?;
                        }
                        _ => return Err(()),
                    }
                }
                _ => return Err(()),
            }
        }
    }

    fn decode_unicode_escape(&mut self) -> Result<char, ()> {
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
        char::from_u32(scalar).ok_or(())
    }

    /// Streams decoded raw UTF-8 bytes of a JSON string literal to `emit`
    /// without intermediate heap allocation. Returning `Ok(false)` stops early.
    pub(super) fn visit_string_literal(
        &mut self,
        mut emit: impl FnMut(&mut JsonWork<'ctx>, &[u8]) -> Result<bool, ()>,
    ) -> Result<bool, ()> {
        self.expect(b'"')?;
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
                let mut extra = 0usize;
                while self.pos < len && extra < 3 && (input[self.pos] & 0xC0) == 0x80 {
                    self.pos += 1;
                    extra += 1;
                }
                if std::str::from_utf8(&input[seg_start..self.pos]).is_err() {
                    return Err(());
                }
            }
            if self.pos > seg_start && !emit(self.work, &input[seg_start..self.pos])? {
                return Ok(false);
            }
            if self.pos >= len {
                return Err(());
            }
            let byte = input[self.pos];
            if byte >= 0x20 && byte != b'"' && byte != b'\\' {
                continue;
            }
            self.pos += 1;
            match byte {
                b'"' => return Ok(true),
                b'\\' => {
                    let escape = self.peek().ok_or(())?;
                    self.pos += 1;
                    let mut buf = [0u8; 4];
                    let decoded: &[u8] = match escape {
                        b'"' => b"\"",
                        b'\\' => b"\\",
                        b'/' => b"/",
                        b'b' => &[8],
                        b'f' => &[12],
                        b'n' => b"\n",
                        b'r' => b"\r",
                        b't' => b"\t",
                        b'u' => self
                            .decode_unicode_escape()?
                            .encode_utf8(&mut buf)
                            .as_bytes(),
                        _ => return Err(()),
                    };
                    if !emit(self.work, decoded)? {
                        return Ok(false);
                    }
                }
                _ => return Err(()),
            }
        }
    }

    pub(super) fn string_literal_accounted(&mut self) -> Result<AccountedVec<u8>, ()> {
        let mut raw = AccountedVec::new();
        self.visit_string_literal(|work, chunk| {
            raw.extend_from_slice(chunk, MAX_JSON_BYTES, work)?;
            Ok(true)
        })?;
        Ok(raw)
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
            self.extend_out(super::strings::format_i64_decimal(value, &mut buf))?;
            return Ok(());
        }
        let value: f64 = lexeme.parse().map_err(|_| ())?;
        if !value.is_finite() {
            return Err(());
        }
        let mut buf = [0u8; 40];
        self.extend_out(format_f64(value, &mut buf))?;
        Ok(())
    }
}

/// Streams decoded bytes of a canonical JSON string literal into `visit`.
pub(super) fn visit_decoded_string(
    literal: &[u8],
    work: &mut JsonWork<'_>,
    mut visit: impl FnMut(&[u8]) -> bool,
) -> Option<bool> {
    let mut parser = Parser::new(literal, work);
    let completed = parser
        .visit_string_literal(|_, chunk| Ok(visit(chunk)))
        .ok()?;
    if completed && !parser.at_end() {
        return None;
    }
    Some(completed)
}

/// Validates and canonicalizes a JSON document into an accounted output buffer.
/// Returns `Err(())` for invalid JSON, nesting deeper than 32 levels,
/// non-finite numbers, output beyond `MAX_JSON_BYTES`, or quota exhaustion
/// (recorded on `work`).
pub(super) fn canonicalize_accounted(
    input: &[u8],
    work: &mut JsonWork<'_>,
) -> Result<AccountedVec<u8>, ()> {
    if input.len() > MAX_JSON_BYTES {
        return Err(());
    }
    let mut parser = Parser::new(input, work);
    let initial = input.len().min(4096);
    if initial > 0 {
        parser
            .out
            .reserve_for(initial, MAX_JSON_BYTES, parser.work)?;
    }
    parser.value()?;
    parser.ws()?;
    if parser.pos != input.len() || parser.out.len() > MAX_JSON_BYTES {
        return Err(());
    }
    Ok(parser.out)
}

#[cfg(test)]
pub(super) fn canonicalize(input: &[u8], work: &mut JsonWork<'_>) -> Result<Vec<u8>, ()> {
    canonicalize_accounted(input, work).map(AccountedVec::into_vec)
}
