use std::collections::BTreeMap;

use dovetail_common::{DovetailError, Result};

/// Owned JSON value representation used for JSON parsing, mutation (`jsonb_set`, `||`, `-`),
/// and pretty/compact text serialization.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

impl JsonValue {
    pub fn parse(input: &str) -> Result<Self> {
        let mut parser = JsonParser {
            bytes: input.as_bytes(),
            pos: 0,
        };
        parser.skip_ws();
        let val = parser.parse_value(0)?;
        parser.skip_ws();
        if parser.pos != parser.bytes.len() {
            return Err(DovetailError::InvalidArgument(format!(
                "Trailing characters in JSON at byte {}",
                parser.pos
            )));
        }
        Ok(val)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            JsonValue::Null => "null",
            JsonValue::Bool(_) => "boolean",
            JsonValue::Int(_) | JsonValue::Float(_) => "number",
            JsonValue::String(_) => "string",
            JsonValue::Array(_) => "array",
            JsonValue::Object(_) => "object",
        }
    }

    pub fn to_json_string(&self) -> String {
        let mut out = String::with_capacity(64);
        self.write_json(&mut out, false, 0);
        out
    }

    pub fn to_json_pretty(&self) -> String {
        let mut out = String::with_capacity(128);
        self.write_json(&mut out, true, 0);
        out
    }

    /// Converts scalar values to PostgreSQL `->>` text representation (unquoted strings, NULL -> None).
    pub fn to_pg_text(&self) -> Option<String> {
        match self {
            JsonValue::Null => None,
            JsonValue::Bool(true) => Some("true".into()),
            JsonValue::Bool(false) => Some("false".into()),
            JsonValue::Int(n) => Some(n.to_string()),
            JsonValue::Float(f) => Some(f.to_string()),
            JsonValue::String(s) => Some(s.clone()),
            JsonValue::Array(_) | JsonValue::Object(_) => Some(self.to_json_string()),
        }
    }

    fn write_json(&self, out: &mut String, pretty: bool, indent: usize) {
        match self {
            JsonValue::Null => out.push_str("null"),
            JsonValue::Bool(true) => out.push_str("true"),
            JsonValue::Bool(false) => out.push_str("false"),
            JsonValue::Int(n) => {
                use std::fmt::Write;
                let _ = write!(out, "{}", n);
            }
            JsonValue::Float(f) => {
                if f.is_finite() {
                    use std::fmt::Write;
                    let _ = write!(out, "{}", f);
                } else {
                    out.push_str("null");
                }
            }
            JsonValue::String(s) => write_escaped_str(s, out),
            JsonValue::Array(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if pretty {
                        out.push('\n');
                        push_indent(out, indent + 2);
                    }
                    item.write_json(out, pretty, indent + 2);
                }
                if pretty {
                    out.push('\n');
                    push_indent(out, indent);
                }
                out.push(']');
            }
            JsonValue::Object(map) => {
                if map.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push('{');
                for (i, (k, v)) in map.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if pretty {
                        out.push('\n');
                        push_indent(out, indent + 2);
                    }
                    write_escaped_str(k, out);
                    out.push(':');
                    if pretty {
                        out.push(' ');
                    }
                    v.write_json(out, pretty, indent + 2);
                }
                if pretty {
                    out.push('\n');
                    push_indent(out, indent);
                }
                out.push('}');
            }
        }
    }
}

fn push_indent(out: &mut String, n: usize) {
    for _ in 0..n {
        out.push(' ');
    }
}

pub(crate) fn write_escaped_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0C' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

const MAX_JSON_DEPTH: usize = 128;

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    #[inline]
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() {
            match self.bytes[self.pos] {
                b' ' | b'\t' | b'\n' | b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsonValue> {
        if depth > MAX_JSON_DEPTH {
            return Err(DovetailError::InvalidArgument(
                "JSON nesting depth limit exceeded".into(),
            ));
        }
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| DovetailError::InvalidArgument("Unexpected EOF in JSON".into()))?;
        match b {
            b'n' => self.parse_literal(b"null", JsonValue::Null),
            b't' => self.parse_literal(b"true", JsonValue::Bool(true)),
            b'f' => self.parse_literal(b"false", JsonValue::Bool(false)),
            b'"' => self.parse_string().map(JsonValue::String),
            b'[' => self.parse_array(depth + 1),
            b'{' => self.parse_object(depth + 1),
            b'-' | b'0'..=b'9' => self.parse_number(),
            other => Err(DovetailError::InvalidArgument(format!(
                "Unexpected byte '{}' at JSON offset {}",
                other as char, self.pos
            ))),
        }
    }

    fn parse_literal(&mut self, expected: &[u8], val: JsonValue) -> Result<JsonValue> {
        if self.bytes.len() >= self.pos + expected.len()
            && &self.bytes[self.pos..self.pos + expected.len()] == expected
        {
            self.pos += expected.len();
            Ok(val)
        } else {
            Err(DovetailError::InvalidArgument(format!(
                "Invalid JSON literal at offset {}",
                self.pos
            )))
        }
    }

    fn parse_string(&mut self) -> Result<String> {
        debug_assert_eq!(self.bytes[self.pos], b'"');
        self.pos += 1;
        let start = self.pos;

        // Fast path: scan for closing quote without escapes (zero per-char allocation!)
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                let s = std::str::from_utf8(&self.bytes[start..self.pos])
                    .map_err(|_| DovetailError::InvalidArgument("Invalid UTF-8 in JSON string".into()))?
                    .to_owned();
                self.pos += 1;
                return Ok(s);
            }
            if b == b'\\' || b < 0x20 {
                break;
            }
            self.pos += 1;
        }

        // Slow path: string contains escape sequences
        let mut out = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| DovetailError::InvalidArgument("Invalid UTF-8 in JSON string".into()))?
            .to_owned();

        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.bytes.get(self.pos).copied().ok_or_else(|| {
                        DovetailError::InvalidArgument("Unterminated escape in JSON string".into())
                    })?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\x08'),
                        b'f' => out.push('\x0C'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let code = self.parse_hex4()?;
                            if (0xD800..=0xDBFF).contains(&code) {
                                // UTF-16 surrogate pair
                                if self.bytes.get(self.pos..self.pos + 2) == Some(b"\\u") {
                                    self.pos += 2;
                                    let low = self.parse_hex4()?;
                                    let cp = 0x10000
                                        + (((code as u32 - 0xD800) << 10)
                                            | (low as u32 - 0xDC00));
                                    let ch = char::from_u32(cp).ok_or_else(|| {
                                        DovetailError::InvalidArgument("Invalid surrogate pair".into())
                                    })?;
                                    out.push(ch);
                                } else {
                                    return Err(DovetailError::InvalidArgument(
                                        "Missing low surrogate in JSON string".into(),
                                    ));
                                }
                            } else {
                                let ch = char::from_u32(code as u32).ok_or_else(|| {
                                    DovetailError::InvalidArgument("Invalid \\u escape".into())
                                })?;
                                out.push(ch);
                            }
                        }
                        _ => {
                            return Err(DovetailError::InvalidArgument(format!(
                                "Invalid JSON escape '\\{}'",
                                esc as char
                            )));
                        }
                    }
                }
                c if c < 0x20 => {
                    return Err(DovetailError::InvalidArgument(
                        "Unescaped control character in JSON string".into(),
                    ));
                }
                _ => {
                    // Decode multi-byte UTF-8 char cleanly
                    let char_start = self.pos - 1;
                    let rem = &self.bytes[char_start..];
                    let s = std::str::from_utf8(rem).or_else(|e| {
                        std::str::from_utf8(&rem[..e.valid_up_to()])
                    }).map_err(|_| DovetailError::InvalidArgument("Invalid UTF-8".into()))?;
                    let ch = s.chars().next().ok_or_else(|| {
                        DovetailError::InvalidArgument("Invalid UTF-8 sequence".into())
                    })?;
                    out.push(ch);
                    self.pos = char_start + ch.len_utf8();
                }
            }
        }
        Err(DovetailError::InvalidArgument(
            "Unterminated JSON string".into(),
        ))
    }

    fn parse_hex4(&mut self) -> Result<u16> {
        if self.pos + 4 > self.bytes.len() {
            return Err(DovetailError::InvalidArgument(
                "Truncated \\uXXXX escape".into(),
            ));
        }
        let s = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
            .map_err(|_| DovetailError::InvalidArgument("Invalid hex in \\u escape".into()))?;
        let v = u16::from_str_radix(s, 16)
            .map_err(|_| DovetailError::InvalidArgument("Invalid hex digit in \\u escape".into()))?;
        self.pos += 4;
        Ok(v)
    }

    fn parse_number(&mut self) -> Result<JsonValue> {
        let start = self.pos;
        let mut is_float = false;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b'0'..=b'9') = self.peek() {
            self.pos += 1;
        }
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            while let Some(b'0'..=b'9') = self.peek() {
                self.pos += 1;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| DovetailError::InvalidArgument("Invalid JSON number".into()))?;
        if !is_float {
            if let Ok(i) = s.parse::<i64>() {
                return Ok(JsonValue::Int(i));
            }
        }
        let f = s
            .parse::<f64>()
            .map_err(|_| DovetailError::InvalidArgument(format!("Invalid JSON number '{}'", s)))?;
        Ok(JsonValue::Float(f))
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsonValue> {
        self.pos += 1; // skip '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsonValue::Array(items));
        }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonValue::Array(items));
                }
                _ => {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Expected ',' or ']' in JSON array at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsonValue> {
        self.pos += 1; // skip '{'
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsonValue::Object(map));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(DovetailError::InvalidArgument(format!(
                    "Expected string key in JSON object at offset {}",
                    self.pos
                )));
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(DovetailError::InvalidArgument(format!(
                    "Expected ':' after key in JSON object at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            // PostgreSQL jsonb semantics: duplicate keys keep the last value
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonValue::Object(map));
                }
                _ => {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Expected ',' or '}}' in JSON object at offset {}",
                        self.pos
                    )));
                }
            }
        }
    }
}
