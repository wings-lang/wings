//! Canonical RFC-8259 JSON parser, renderer, and query helpers matching
//! `wings-runtime`'s `json_codec` semantics without extra crate dependencies.

use super::EvalFault;

pub(crate) const MAX_JSON_DEPTH: usize = 32;
pub(crate) const MAX_JSON_BYTES: usize = 4 << 20;

#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Arr(Vec<JsonValue>),
    Obj(Vec<(String, JsonValue)>),
}

impl JsonValue {
    pub(crate) fn kind_code(&self) -> i64 {
        match self {
            Self::Null => 0,
            Self::Bool(_) => 1,
            Self::Int(_) => 2,
            Self::Float(_) => 3,
            Self::Str(_) => 4,
            Self::Arr(_) => 5,
            Self::Obj(_) => 6,
        }
    }

    pub(crate) fn len(&self) -> i64 {
        match self {
            Self::Arr(items) => items.len() as i64,
            Self::Obj(entries) => entries.len() as i64,
            _ => 0,
        }
    }

    pub(crate) fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            Self::Obj(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub(crate) fn at(&self, index: i64) -> Option<&JsonValue> {
        let index = usize::try_from(index).ok()?;
        match self {
            Self::Arr(items) => items.get(index),
            _ => None,
        }
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        match self {
            Self::Obj(entries) => entries.iter().map(|(k, _)| k.clone()).collect(),
            _ => Vec::new(),
        }
    }

    pub(crate) fn set(&self, key: String, value: JsonValue) -> Result<JsonValue, EvalFault> {
        let Self::Obj(entries) = self else {
            return Err(EvalFault::InvalidJson);
        };
        let mut next = entries.clone();
        if let Some((_, slot)) = next.iter_mut().find(|(k, _)| k == &key) {
            *slot = value;
        } else {
            next.push((key, value));
        }
        let result = Self::Obj(next);
        if result.render().len() > MAX_JSON_BYTES {
            return Err(EvalFault::InvalidJson);
        }
        Ok(result)
    }

    pub(crate) fn push(&self, item: JsonValue) -> Result<JsonValue, EvalFault> {
        let Self::Arr(items) = self else {
            return Err(EvalFault::InvalidJson);
        };
        let mut next = items.clone();
        next.push(item);
        let result = Self::Arr(next);
        if result.render().len() > MAX_JSON_BYTES {
            return Err(EvalFault::InvalidJson);
        }
        Ok(result)
    }

    pub(crate) fn extend(&self, extra: Vec<JsonValue>) -> Result<JsonValue, EvalFault> {
        let Self::Arr(items) = self else {
            return Err(EvalFault::InvalidJson);
        };
        let mut next = items.clone();
        next.extend(extra);
        let result = Self::Arr(next);
        if result.render().len() > MAX_JSON_BYTES {
            return Err(EvalFault::InvalidJson);
        }
        Ok(result)
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        self.write_into(&mut out);
        out
    }

    fn write_into(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(true) => out.push_str("true"),
            Self::Bool(false) => out.push_str("false"),
            Self::Int(n) => out.push_str(&n.to_string()),
            Self::Float(f) => {
                let mut buf = [0u8; 40];
                let bytes = wings_stdlib::number::format_f64(*f, &mut buf);
                out.push_str(std::str::from_utf8(bytes).unwrap_or("null"));
            }
            Self::Str(s) => write_escaped_string(s, out),
            Self::Arr(items) => {
                out.push('[');
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    item.write_into(out);
                }
                out.push(']');
            }
            Self::Obj(entries) => {
                out.push('{');
                for (idx, (k, v)) in entries.iter().enumerate() {
                    if idx > 0 {
                        out.push(',');
                    }
                    write_escaped_string(k, out);
                    out.push(':');
                    v.write_into(out);
                }
                out.push('}');
            }
        }
    }
}

fn write_escaped_string(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as u32;
                out.push_str(&format!("\\u{code:04x}"));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub(crate) fn parse_canonical(input: &str) -> Option<JsonValue> {
    if input.len() > MAX_JSON_BYTES {
        return None;
    }
    let mut parser = Parser {
        bytes: input.as_bytes(),
        pos: 0,
        depth: 0,
    };
    let value = parser.parse_value()?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return None;
    }
    if value.render().len() > MAX_JSON_BYTES {
        return None;
    }
    Some(value)
}

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn skip_ws(&mut self) {
        while self
            .bytes
            .get(self.pos)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn eat(&mut self, expected: &[u8]) -> Option<()> {
        if self.bytes.get(self.pos..)?.starts_with(expected) {
            self.pos += expected.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_value(&mut self) -> Option<JsonValue> {
        self.skip_ws();
        match self.peek()? {
            b'n' => {
                self.eat(b"null")?;
                Some(JsonValue::Null)
            }
            b't' => {
                self.eat(b"true")?;
                Some(JsonValue::Bool(true))
            }
            b'f' => {
                self.eat(b"false")?;
                Some(JsonValue::Bool(false))
            }
            b'"' => Some(JsonValue::Str(self.parse_string()?)),
            b'[' => self.parse_array(),
            b'{' => self.parse_object(),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => None,
        }
    }

    fn parse_array(&mut self) -> Option<JsonValue> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Some(JsonValue::Arr(items));
        }
        loop {
            items.push(self.parse_value()?);
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b']' => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Some(JsonValue::Arr(items));
                }
                _ => return None,
            }
        }
    }

    fn parse_object(&mut self) -> Option<JsonValue> {
        self.depth += 1;
        if self.depth > MAX_JSON_DEPTH {
            return None;
        }
        self.pos += 1;
        self.skip_ws();
        let mut entries: Vec<(String, JsonValue)> = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Some(JsonValue::Obj(entries));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return None;
            }
            self.pos += 1;
            let value = self.parse_value()?;
            // Keep first occurrence of duplicate object keys (matches `json_codec.rs`).
            if !entries.iter().any(|(existing, _)| existing == &key) {
                entries.push((key, value));
            }
            self.skip_ws();
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Some(JsonValue::Obj(entries));
                }
                _ => return None,
            }
        }
    }

    fn parse_string(&mut self) -> Option<String> {
        if self.peek() != Some(b'"') {
            return None;
        }
        self.pos += 1;
        let mut out = String::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'"' => {
                    self.pos += 1;
                    return Some(out);
                }
                b'\\' => {
                    self.pos += 1;
                    let esc = *self.bytes.get(self.pos)?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{08}'),
                        b'f' => out.push('\u{0C}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let unit = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&unit) {
                                self.eat(b"\\u")?;
                                let low = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&low) {
                                    return None;
                                }
                                let code = 0x10000
                                    + (((u32::from(unit) - 0xD800) << 10)
                                        | (u32::from(low) - 0xDC00));
                                out.push(char::from_u32(code)?);
                            } else if (0xDC00..=0xDFFF).contains(&unit) {
                                return None;
                            } else {
                                out.push(char::from_u32(u32::from(unit))?);
                            }
                        }
                        _ => return None,
                    }
                }
                0x00..=0x1F => return None,
                _ => {
                    let rest = std::str::from_utf8(&self.bytes[self.pos..]).ok()?;
                    let ch = rest.chars().next()?;
                    out.push(ch);
                    self.pos += ch.len_utf8();
                }
            }
        }
        None
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        let hex = std::str::from_utf8(slice).ok()?;
        let value = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(value)
    }

    fn parse_number(&mut self) -> Option<JsonValue> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek()? {
            b'0' => self.pos += 1,
            b'1'..=b'9' => {
                self.pos += 1;
                while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                    self.pos += 1;
                }
            }
            _ => return None,
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.peek().is_some_and(|b| b.is_ascii_digit()) {
                return None;
            }
            while self.peek().is_some_and(|b| b.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        let lexeme = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        if !is_float
            && let Ok(int_val) = lexeme.parse::<i64>()
            && lexeme != "-0"
        {
            return Some(JsonValue::Int(int_val));
        }
        let float_val = lexeme.parse::<f64>().ok()?;
        float_val.is_finite().then_some(JsonValue::Float(float_val))
    }
}
