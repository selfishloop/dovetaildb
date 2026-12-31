use std::borrow::Cow;
use std::collections::BTreeMap;

use dovetail_common::{DovetailError, Result};

use crate::dict::{Interner, JsonKeyDict, KeyId};

/// Logical DJB value type exposed to operators, GIN tokenizer, and SQL execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DjbTag {
    Null = 0,
    False = 1,
    True = 2,
    Int64 = 3,
    Float64 = 4,
    String = 5,
    Array = 6,
    Object = 7,
}

// Compact on-wire tags (transparently decoded by DjbRef as logical DjbTag variants!)
const WIRE_NULL: u8 = 0;
const WIRE_FALSE: u8 = 1;
const WIRE_TRUE: u8 = 2;
const WIRE_INT64: u8 = 3;
const WIRE_FLOAT64: u8 = 4;
const WIRE_STR32: u8 = 5;
const WIRE_ARR32: u8 = 6;
const WIRE_OBJ32: u8 = 7;
const WIRE_INT16: u8 = 8;
const WIRE_INT32: u8 = 9;
const WIRE_STR8: u8 = 10;
const WIRE_ARR16: u8 = 11;
const WIRE_OBJ16: u8 = 12;
/// Digits of a number that neither an `i64` nor an `f64` holds exactly.
const WIRE_NUMBER: u8 = 13;

/// Pre-compiled JSON path step allowing nanosecond-speed traversal across millions of rows
/// with ZERO string hashing or dictionary lookups inside the hot loop!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompiledPathStep {
    Key(KeyId),
    Index(isize),
}

pub fn compile_path_segments(segments: &[&str], dict: &JsonKeyDict) -> Option<Vec<CompiledPathStep>> {
    let mut steps = Vec::with_capacity(segments.len());
    for &seg in segments {
        if let Ok(idx) = seg.parse::<isize>() {
            steps.push(CompiledPathStep::Index(idx));
        } else {
            let kid = dict.lookup(seg)?;
            steps.push(CompiledPathStep::Key(kid));
        }
    }
    Some(steps)
}

pub fn compile_json_path(path: &str, dict: &JsonKeyDict) -> Option<Vec<CompiledPathStep>> {
    let mut s = path.trim();
    if let Some(rest) = s.strip_prefix('$') {
        s = rest;
    }
    let mut steps = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'.' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                let key = &s[start..i];
                if !key.is_empty() {
                    steps.push(CompiledPathStep::Key(dict.lookup(key)?));
                }
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                let inside = s[start..i].trim();
                if i < bytes.len() && bytes[i] == b']' {
                    i += 1;
                }
                if (inside.starts_with('"') && inside.ends_with('"'))
                    || (inside.starts_with('\'') && inside.ends_with('\''))
                {
                    let key = &inside[1..inside.len() - 1];
                    steps.push(CompiledPathStep::Key(dict.lookup(key)?));
                } else {
                    let idx = inside.parse::<isize>().ok()?;
                    steps.push(CompiledPathStep::Index(idx));
                }
            }
            _ => {
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                let key = &s[start..i];
                if !key.is_empty() {
                    steps.push(CompiledPathStep::Key(dict.lookup(key)?));
                }
            }
        }
    }
    Some(steps)
}

#[inline]
fn encode_int_compact(n: i64, out: &mut Vec<u8>) {
    if n >= i16::MIN as i64 && n <= i16::MAX as i64 {
        out.push(WIRE_INT16);
        out.extend_from_slice(&(n as i16).to_le_bytes());
    } else if n >= i32::MIN as i64 && n <= i32::MAX as i64 {
        out.push(WIRE_INT32);
        out.extend_from_slice(&(n as i32).to_le_bytes());
    } else {
        out.push(WIRE_INT64);
        out.extend_from_slice(&n.to_le_bytes());
    }
}

#[inline]
fn encode_str_compact(b: &[u8], out: &mut Vec<u8>) {
    if b.len() <= 255 {
        out.push(WIRE_STR8);
        out.push(b.len() as u8);
        out.extend_from_slice(b);
    } else {
        out.push(WIRE_STR32);
        out.extend_from_slice(&(b.len() as u32).to_le_bytes());
        out.extend_from_slice(b);
    }
}

/// Makes room for a header of `len` bytes in front of `out[start..]`.
fn open_header(out: &mut Vec<u8>, start: usize, len: usize) -> &mut [u8] {
    let end = out.len();
    out.resize(end + len, 0);
    out.copy_within(start..end, start + len);
    &mut out[start..start + len]
}

/// Turns the elements `out[start..]` into an array, whose `offsets` are relative to `start`.
fn close_array(out: &mut Vec<u8>, start: usize, offsets: impl ExactSizeIterator<Item = usize>) {
    let count = offsets.len();
    let payload = out.len() - start;
    let compact = 4 + count * 2;
    if count <= 255 && compact + payload <= u16::MAX as usize {
        let header = open_header(out, start, compact);
        header[0] = WIRE_ARR16;
        header[1..3].copy_from_slice(&((compact + payload) as u16).to_le_bytes());
        header[3] = count as u8;
        for (slot, offset) in header[4..].chunks_exact_mut(2).zip(offsets) {
            slot.copy_from_slice(&((compact + offset) as u16).to_le_bytes());
        }
    } else {
        let full = 9 + count * 4;
        let header = open_header(out, start, full);
        header[0] = WIRE_ARR32;
        header[1..5].copy_from_slice(&((full + payload) as u32).to_le_bytes());
        header[5..9].copy_from_slice(&(count as u32).to_le_bytes());
        for (slot, offset) in header[9..].chunks_exact_mut(4).zip(offsets) {
            slot.copy_from_slice(&((full + offset) as u32).to_le_bytes());
        }
    }
}

/// Turns the values `out[start..]` into an object, whose `entries` are sorted by key, with offsets
/// relative to `start`.
fn close_object(out: &mut Vec<u8>, start: usize, entries: &[(KeyId, usize)]) {
    let count = entries.len();
    let max_kid = entries.last().map_or(0, |(k, _)| *k);
    let payload = out.len() - start;
    let compact = 4 + count * 4;
    if count <= 255 && max_kid <= u16::MAX as u32 && compact + payload <= u16::MAX as usize {
        let header = open_header(out, start, compact);
        header[0] = WIRE_OBJ16;
        header[1..3].copy_from_slice(&((compact + payload) as u16).to_le_bytes());
        header[3] = count as u8;
        for (slot, &(kid, offset)) in header[4..].chunks_exact_mut(4).zip(entries) {
            slot[..2].copy_from_slice(&(kid as u16).to_le_bytes());
            slot[2..].copy_from_slice(&((compact + offset) as u16).to_le_bytes());
        }
    } else {
        let full = 9 + count * 8;
        let header = open_header(out, start, full);
        header[0] = WIRE_OBJ32;
        header[1..5].copy_from_slice(&((full + payload) as u32).to_le_bytes());
        header[5..9].copy_from_slice(&(count as u32).to_le_bytes());
        for (slot, &(kid, offset)) in header[9..].chunks_exact_mut(8).zip(entries) {
            slot[..4].copy_from_slice(&kid.to_le_bytes());
            slot[4..].copy_from_slice(&((full + offset) as u32).to_le_bytes());
        }
    }
}

/// Builds an array of values that are already encoded.
pub fn build_array<'a>(items: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let (mut out, mut offsets) = (vec![], vec![]);
    for item in items {
        offsets.push(out.len());
        out.extend_from_slice(item);
    }
    close_array(&mut out, 0, offsets.into_iter());
    out
}

/// Builds an object of values that are already encoded. Of equal keys the last one is kept.
pub fn build_object<'a>(entries: impl IntoIterator<Item = (KeyId, &'a [u8])>) -> Vec<u8> {
    let entries: BTreeMap<KeyId, &[u8]> = entries.into_iter().collect();
    let (mut out, mut offsets) = (vec![], vec![]);
    for (key, value) in entries {
        offsets.push((key, out.len()));
        out.extend_from_slice(value);
    }
    close_object(&mut out, 0, &offsets);
    out
}

pub fn build_string(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() + 5);
    encode_str_compact(s.as_bytes(), &mut out);
    out
}

pub fn build_bool(b: bool) -> Vec<u8> {
    vec![if b { WIRE_TRUE } else { WIRE_FALSE }]
}

pub fn build_null() -> Vec<u8> {
    vec![WIRE_NULL]
}

fn invalid(what: &str) -> DovetailError {
    DovetailError::sql("22P02", format!("invalid input syntax for type json: {what}"))
}

/// `text` must be a number as JSON writes it. Digits are never lost.
pub fn build_number(text: &str) -> Result<Vec<u8>> {
    let mut out = vec![];
    encode_number(text, &mut out)?;
    Ok(out)
}

/// The most digits that PostgreSQL's `numeric` has after the decimal point.
const MAX_DIGITS: i64 = 16383;

fn encode_number(text: &str, out: &mut Vec<u8>) -> Result<()> {
    if let Ok(n) = text.parse::<i64>() {
        encode_int_compact(n, out);
        return Ok(());
    }
    let plain = plain_number(text)?;
    if let Ok(n) = plain.parse::<i64>() {
        encode_int_compact(n, out);
        return Ok(());
    }
    match plain.parse::<f64>() {
        // Most fractions are stored in 9 bytes, the others as text.
        Ok(n) if n.to_string() == plain => {
            out.push(WIRE_FLOAT64);
            out.extend_from_slice(&n.to_le_bytes());
        }
        _ => {
            out.push(WIRE_NUMBER);
            out.extend_from_slice(&(plain.len() as u16).to_le_bytes());
            out.extend_from_slice(plain.as_bytes());
        }
    }
    Ok(())
}

/// Writes a number without an exponent and without `-0`.
fn plain_number(text: &str) -> Result<String> {
    let (negative, rest) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let (mantissa, exponent) = match rest.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i64>().unwrap_or(i64::MAX / 2)),
        None => (rest, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let mut digits = format!("{whole}{fraction}");
    let mut scale = fraction.len() as i64 - exponent;
    if digits.bytes().all(|b| b == b'0') {
        digits = "0".into();
        scale = scale.max(0);
    }
    if scale > MAX_DIGITS || digits.len() as i64 - scale > MAX_DIGITS {
        return Err(DovetailError::sql("22003", "value overflows numeric format"));
    }
    if scale < 0 {
        digits.push_str(&"0".repeat(-scale as usize));
        scale = 0;
    }
    let scale = scale as usize;
    if digits.len() <= scale {
        digits.insert_str(0, &"0".repeat(scale + 1 - digits.len()));
    }
    let zeros = digits.len() - scale - 1;
    let leading = digits.bytes().take_while(|b| *b == b'0').count().min(zeros);
    digits.drain(..leading);
    if scale > 0 {
        digits.insert(digits.len() - scale, '.');
    }
    if negative && digits.bytes().any(|b| (b'1'..=b'9').contains(&b)) {
        digits.insert(0, '-');
    }
    Ok(digits)
}

/// Reads JSON text. Of equal keys in an object the last one is kept.
pub fn parse_json_to_djb(json_text: &str, dict: &JsonKeyDict) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(json_text.len());
    Parser { text: json_text, pos: 0, dict: Some(Interner::new(dict)), open: Vec::with_capacity(16), last_key: None, last_first: None }.whole(&mut out)?;
    Ok(out)
}

/// What kind of value a text has. An error like that of [`parse_json_to_djb`] if it is not JSON.
pub fn json_text_kind(json_text: &str) -> Result<&'static str> {
    Parser { text: json_text, pos: 0, dict: None, open: vec![], last_key: None, last_first: None }.whole(&mut vec![])?;
    Ok(match json_text.trim_start_matches([' ', '\t', '\n', '\r']).as_bytes().first() {
        Some(b'{') => "object",
        Some(b'[') => "array",
        Some(b'"') => "string",
        Some(b't' | b'f') => "boolean",
        Some(b'n') => "null",
        _ => "number",
    })
}

const MAX_NESTING: usize = if cfg!(debug_assertions) { 200 } else { 500 };

struct Parser<'a> {
    text: &'a str,
    pos: usize,
    /// Without it the text is only checked and nothing is written.
    dict: Option<Interner<'a>>,
    /// Entries of the objects and arrays being parsed, the innermost last. Arrays have no keys.
    open: Vec<(KeyId, usize)>,
    /// The last key, and the first one of the last object that has ended. Ids are given in order of
    /// appearance, so in documents of one kind the next key mostly has the next id, or it is that of the next
    /// object in an array.
    last_key: Option<KeyId>,
    last_first: Option<KeyId>,
}

impl<'a> Parser<'a> {
    fn whole(&mut self, out: &mut Vec<u8>) -> Result<()> {
        self.value(out, 0)?;
        self.skip_space();
        if self.pos < self.text.len() {
            return Err(invalid("unexpected characters at the end"));
        }
        Ok(())
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.pos).copied()
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.pos += found as usize;
        found
    }

    fn value(&mut self, out: &mut Vec<u8>, depth: usize) -> Result<()> {
        if depth > MAX_NESTING {
            return Err(DovetailError::sql("54001", "JSON is nested too deeply"));
        }
        self.skip_space();
        match self.peek().ok_or_else(|| invalid("unexpected end"))? {
            b'"' => {
                let s = self.string()?;
                if self.dict.is_some() {
                    encode_str_compact(s.as_bytes(), out);
                }
                Ok(())
            }
            b'-' | b'0'..=b'9' => self.number(out),
            b'[' => self.array(out, depth + 1),
            b'{' => self.object(out, depth + 1),
            _ => {
                for (word, tag) in [("null", WIRE_NULL), ("true", WIRE_TRUE), ("false", WIRE_FALSE)] {
                    if self.text.as_bytes()[self.pos..].starts_with(word.as_bytes()) {
                        self.pos += word.len();
                        if self.dict.is_some() {
                            out.push(tag);
                        }
                        return Ok(());
                    }
                }
                Err(invalid("unexpected token"))
            }
        }
    }

    fn string(&mut self) -> Result<Cow<'a, str>> {
        self.pos += 1;
        let start = self.pos;
        let mut unescaped: Option<String> = None;
        let mut copied = start;
        loop {
            let rest = &self.text.as_bytes()[self.pos..];
            let is_special = |b: &u8| matches!(b, b'"' | b'\\' | 0..0x20);
            let plain = rest.iter().position(is_special).ok_or_else(|| invalid("unterminated string"))?;
            self.pos += plain;
            match rest[plain] {
                b'"' => {
                    let rest = &self.text[copied..self.pos];
                    self.pos += 1;
                    return Ok(match unescaped {
                        None => Cow::Borrowed(rest),
                        Some(mut s) => {
                            s.push_str(rest);
                            Cow::Owned(s)
                        }
                    });
                }
                b'\\' => {
                    let out = unescaped.get_or_insert_default();
                    out.push_str(&self.text[copied..self.pos]);
                    self.pos += 1;
                    let c = self.escape()?;
                    unescaped.get_or_insert_default().push(c);
                    copied = self.pos;
                }
                _ => return Err(invalid("control characters in a string must be escaped")),
            }
        }
    }

    fn escape(&mut self) -> Result<char> {
        let byte = self.peek().ok_or_else(|| invalid("unterminated string"))?;
        if !byte.is_ascii() {
            return Err(invalid("invalid escape sequence"));
        }
        self.pos += 1;
        Ok(match byte {
            b'"' | b'\\' | b'/' => byte as char,
            b'b' => '\x08',
            b'f' => '\x0c',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let mut code = self.hex()?;
                if (0xd800..0xdc00).contains(&code) && self.eat(b'\\') && self.eat(b'u') {
                    let low = self.hex()?;
                    if !(0xdc00..0xe000).contains(&low) {
                        return Err(invalid("invalid surrogate pair"));
                    }
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                }
                if code == 0 {
                    return Err(DovetailError::sql("22P05", "unsupported Unicode escape sequence"));
                }
                char::from_u32(code).ok_or_else(|| invalid("invalid surrogate pair"))?
            }
            _ => return Err(invalid("invalid escape sequence")),
        })
    }

    fn hex(&mut self) -> Result<u32> {
        let mut code = 0;
        for _ in 0..4 {
            let digit = self.peek().and_then(|b| (b as char).to_digit(16));
            code = code * 16 + digit.ok_or_else(|| invalid("\"\\u\" must be followed by four hexadecimal digits"))?;
            self.pos += 1;
        }
        Ok(code)
    }

    fn digits(&mut self) -> Result<usize> {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        if self.pos == start {
            return Err(invalid("invalid number"));
        }
        Ok(self.pos - start)
    }

    fn number(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let start = self.pos;
        self.eat(b'-');
        let zero = self.peek() == Some(b'0');
        if self.digits()? > 1 && zero {
            return Err(invalid("invalid number"));
        }
        if self.eat(b'.') {
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            self.digits()?;
        }
        if self.peek().is_some_and(|b| b.is_ascii_alphanumeric()) {
            return Err(invalid("invalid number"));
        }
        // Any number of 18 characters without an exponent can be stored.
        let text = &self.text[start..self.pos];
        if self.dict.is_none() && text.len() <= 18 && !text.contains(['e', 'E']) {
            return Ok(());
        }
        encode_number(text, out)
    }

    fn array(&mut self, out: &mut Vec<u8>, depth: usize) -> Result<()> {
        self.pos += 1;
        let (start, first) = (out.len(), self.open.len());
        self.skip_space();
        if !self.eat(b']') {
            loop {
                if self.dict.is_some() {
                    self.open.push((0, out.len() - start));
                }
                self.value(out, depth)?;
                self.skip_space();
                if self.eat(b']') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(invalid("expected \",\" or \"]\""));
                }
            }
        }
        if self.dict.is_none() {
            return Ok(());
        }
        close_array(out, start, self.open[first..].iter().map(|&(_, offset)| offset));
        self.open.truncate(first);
        Ok(())
    }

    fn object(&mut self, out: &mut Vec<u8>, depth: usize) -> Result<()> {
        self.pos += 1;
        let (start, first) = (out.len(), self.open.len());
        self.skip_space();
        if !self.eat(b'}') {
            loop {
                self.skip_space();
                if self.peek() != Some(b'"') {
                    return Err(invalid("expected a string as key"));
                }
                let key = self.string()?;
                if let Some(dict) = &mut self.dict {
                    let key = dict.intern([self.last_key.map(|k| k.wrapping_add(1)), self.last_first], &key);
                    self.last_key = Some(key);
                    self.open.push((key, 0));
                }
                self.skip_space();
                if !self.eat(b':') {
                    return Err(invalid("expected \":\""));
                }
                if self.dict.is_some() {
                    self.open.last_mut().expect("the key").1 = out.len() - start;
                }
                self.value(out, depth)?;
                self.skip_space();
                if self.eat(b'}') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(invalid("expected \",\" or \"}\""));
                }
            }
        }
        if self.dict.is_none() {
            return Ok(());
        }
        let entries = &mut self.open[first..];
        self.last_first = entries.first().map(|(k, _)| *k);
        // Entries with the same key stay in their order, so the last one can be found.
        entries.sort_by_key(|(k, _)| *k);
        if entries.windows(2).any(|w| w[0].0 == w[1].0) {
            let kept: Vec<(KeyId, usize)> = (0..entries.len())
                .filter(|&i| entries.get(i + 1).is_none_or(|next| next.0 != entries[i].0))
                .map(|i| entries[i])
                .collect();
            // Copies the values, so that the replaced ones do not take space.
            let body = out.split_off(start);
            let object = build_object(kept.iter().map(|&(k, offset)| (k, DjbRef { data: &body[offset..] }.as_bytes())));
            out.extend(object);
        } else {
            close_object(out, start, entries);
        }
        self.open.truncate(first);
        Ok(())
    }
}

// ============================================================================
// Zero-Copy DjbRef<'a> Reader (handles both Compact & 32-bit wire encodings)
// ============================================================================

/// Zero-copy borrowed reference to a `DJB` binary value directly inside a B+Tree page buffer.
///
/// Supports O(log k) integer-keyed object lookups and O(1) array indexing without deserializing!
#[derive(Clone, Copy, Debug)]
pub struct DjbRef<'a> {
    data: &'a [u8],
}

impl<'a> DjbRef<'a> {
    #[inline]
    pub fn new(data: &'a [u8]) -> Result<Self> {
        if data.is_empty() || data[0] > WIRE_NUMBER {
            return Err(DovetailError::Corruption("Invalid DJB binary header".into()));
        }
        Ok(Self { data })
    }

    #[inline]
    pub fn as_bytes(&self) -> &'a [u8] {
        let len = self.encoded_len();
        &self.data[..len]
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        match self.data[0] {
            WIRE_NULL | WIRE_FALSE | WIRE_TRUE => 1,
            WIRE_INT16 => 3,
            WIRE_INT32 => 5,
            WIRE_INT64 | WIRE_FLOAT64 => 9,
            WIRE_STR8 => 2 + self.data[1] as usize,
            WIRE_NUMBER => 3 + u16::from_le_bytes([self.data[1], self.data[2]]) as usize,
            WIRE_STR32 => 5 + u32::from_le_bytes(self.data[1..5].try_into().unwrap()) as usize,
            WIRE_ARR16 | WIRE_OBJ16 => {
                u16::from_le_bytes(self.data[1..3].try_into().unwrap()) as usize
            }
            WIRE_ARR32 | WIRE_OBJ32 => {
                u32::from_le_bytes(self.data[1..5].try_into().unwrap()) as usize
            }
            _ => 1,
        }
    }

    #[inline]
    pub fn tag(&self) -> DjbTag {
        match self.data[0] {
            WIRE_NULL => DjbTag::Null,
            WIRE_FALSE => DjbTag::False,
            WIRE_TRUE => DjbTag::True,
            WIRE_INT16 | WIRE_INT32 | WIRE_INT64 => DjbTag::Int64,
            WIRE_FLOAT64 | WIRE_NUMBER => DjbTag::Float64,
            WIRE_STR8 | WIRE_STR32 => DjbTag::String,
            WIRE_ARR16 | WIRE_ARR32 => DjbTag::Array,
            WIRE_OBJ16 | WIRE_OBJ32 => DjbTag::Object,
            _ => DjbTag::Null,
        }
    }

    #[inline]
    pub fn type_name(&self) -> &'static str {
        match self.tag() {
            DjbTag::Null => "null",
            DjbTag::False | DjbTag::True => "boolean",
            DjbTag::Int64 | DjbTag::Float64 => "number",
            DjbTag::String => "string",
            DjbTag::Array => "array",
            DjbTag::Object => "object",
        }
    }

    #[inline]
    pub fn is_null(&self) -> bool {
        self.data[0] == WIRE_NULL
    }

    #[inline]
    pub fn as_bool(&self) -> Option<bool> {
        match self.data[0] {
            WIRE_FALSE => Some(false),
            WIRE_TRUE => Some(true),
            _ => None,
        }
    }

    #[inline]
    pub fn as_i64(&self) -> Option<i64> {
        match self.data[0] {
            WIRE_INT16 => Some(i16::from_le_bytes(self.data[1..3].try_into().unwrap()) as i64),
            WIRE_INT32 => Some(i32::from_le_bytes(self.data[1..5].try_into().unwrap()) as i64),
            WIRE_INT64 => Some(i64::from_le_bytes(self.data[1..9].try_into().unwrap())),
            _ => None,
        }
    }

    #[inline]
    pub fn as_f64(&self) -> Option<f64> {
        match self.data[0] {
            WIRE_FLOAT64 => Some(f64::from_le_bytes(self.data[1..9].try_into().unwrap())),
            WIRE_INT16 | WIRE_INT32 | WIRE_INT64 => self.as_i64().map(|v| v as f64),
            WIRE_NUMBER => self.digits()?.parse().ok(),
            _ => None,
        }
    }

    fn digits(&self) -> Option<&'a str> {
        std::str::from_utf8(&self.data[3..self.encoded_len()]).ok()
    }

    /// A number with all its digits.
    pub fn number_text(&self) -> Option<String> {
        match self.data[0] {
            WIRE_NUMBER => self.digits().map(str::to_owned),
            WIRE_FLOAT64 => self.as_f64().map(|n| n.to_string()),
            _ => self.as_i64().map(|n| n.to_string()),
        }
    }

    #[inline]
    pub fn as_str(&self) -> Option<&'a str> {
        match self.data[0] {
            WIRE_STR8 => {
                let len = self.data[1] as usize;
                std::str::from_utf8(&self.data[2..2 + len]).ok()
            }
            WIRE_STR32 => {
                let len = u32::from_le_bytes(self.data[1..5].try_into().unwrap()) as usize;
                std::str::from_utf8(&self.data[5..5 + len]).ok()
            }
            _ => None,
        }
    }

    #[inline]
    pub fn array_len(&self) -> Option<usize> {
        match self.data[0] {
            WIRE_ARR16 => Some(self.data[3] as usize),
            WIRE_ARR32 => Some(u32::from_le_bytes(self.data[5..9].try_into().unwrap()) as usize),
            _ => None,
        }
    }

    /// O(1) random array element access with PostgreSQL negative index support (`-1` = last element).
    #[inline]
    pub fn array_get(&self, idx: isize) -> Option<DjbRef<'a>> {
        let len = self.array_len()? as isize;
        let real_idx = if idx < 0 { len + idx } else { idx };
        if real_idx < 0 || real_idx >= len {
            return None;
        }
        let off = match self.data[0] {
            WIRE_ARR16 => {
                let pos = 4 + (real_idx as usize) * 2;
                u16::from_le_bytes(self.data[pos..pos + 2].try_into().unwrap()) as usize
            }
            WIRE_ARR32 => {
                let pos = 9 + (real_idx as usize) * 4;
                u32::from_le_bytes(self.data[pos..pos + 4].try_into().unwrap()) as usize
            }
            _ => return None,
        };
        Some(DjbRef {
            data: &self.data[off..],
        })
    }

    #[inline]
    pub fn object_len(&self) -> Option<usize> {
        match self.data[0] {
            WIRE_OBJ16 => Some(self.data[3] as usize),
            WIRE_OBJ32 => Some(u32::from_le_bytes(self.data[5..9].try_into().unwrap()) as usize),
            _ => None,
        }
    }

    /// O(log k) integer binary search by interned `KeyId` — ZERO string compares, ZERO heap allocations!
    #[inline]
    pub fn object_get_by_key_id(&self, target_key_id: KeyId) -> Option<DjbRef<'a>> {
        match self.data[0] {
            WIRE_OBJ16 => {
                if target_key_id > u16::MAX as u32 {
                    return None;
                }
                let target16 = target_key_id as u16;
                let count = self.data[3] as usize;
                let mut lo = 0usize;
                let mut hi = count;
                while lo < hi {
                    let mid = lo + ((hi - lo) >> 1);
                    let pos = 4 + mid * 4;
                    let kid = u16::from_le_bytes(self.data[pos..pos + 2].try_into().unwrap());
                    match kid.cmp(&target16) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                        std::cmp::Ordering::Equal => {
                            let off =
                                u16::from_le_bytes(self.data[pos + 2..pos + 4].try_into().unwrap())
                                    as usize;
                            return Some(DjbRef {
                                data: &self.data[off..],
                            });
                        }
                    }
                }
                None
            }
            WIRE_OBJ32 => {
                let count = u32::from_le_bytes(self.data[5..9].try_into().unwrap()) as usize;
                let mut lo = 0usize;
                let mut hi = count;
                while lo < hi {
                    let mid = lo + ((hi - lo) >> 1);
                    let pos = 9 + mid * 8;
                    let kid = u32::from_le_bytes(self.data[pos..pos + 4].try_into().unwrap());
                    match kid.cmp(&target_key_id) {
                        std::cmp::Ordering::Less => lo = mid + 1,
                        std::cmp::Ordering::Greater => hi = mid,
                        std::cmp::Ordering::Equal => {
                            let off =
                                u32::from_le_bytes(self.data[pos + 4..pos + 8].try_into().unwrap())
                                    as usize;
                            return Some(DjbRef {
                                data: &self.data[off..],
                            });
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }

    #[inline]
    pub fn object_get(&self, key: &str, dict: &JsonKeyDict) -> Option<DjbRef<'a>> {
        let kid = dict.lookup(key)?;
        self.object_get_by_key_id(kid)
    }

    pub fn object_entries(&self) -> Option<ObjectEntriesIter<'a>> {
        match self.data[0] {
            WIRE_OBJ16 => Some(ObjectEntriesIter {
                data: self.data,
                compact: true,
                idx: 0,
                count: self.data[3] as usize,
            }),
            WIRE_OBJ32 => Some(ObjectEntriesIter {
                data: self.data,
                compact: false,
                idx: 0,
                count: u32::from_le_bytes(self.data[5..9].try_into().unwrap()) as usize,
            }),
            _ => None,
        }
    }

    pub fn array_iter(&self) -> Option<ArrayIter<'a>> {
        match self.data[0] {
            WIRE_ARR16 => Some(ArrayIter {
                data: self.data,
                compact: true,
                idx: 0,
                count: self.data[3] as usize,
            }),
            WIRE_ARR32 => Some(ArrayIter {
                data: self.data,
                compact: false,
                idx: 0,
                count: u32::from_le_bytes(self.data[5..9].try_into().unwrap()) as usize,
            }),
            _ => None,
        }
    }

    #[inline]
    pub fn extract_compiled_path(&self, steps: &[CompiledPathStep]) -> Option<DjbRef<'a>> {
        let mut cur = *self;
        for &step in steps {
            cur = match step {
                CompiledPathStep::Key(kid) => cur.object_get_by_key_id(kid)?,
                CompiledPathStep::Index(idx) => cur.array_get(idx)?,
            };
        }
        Some(cur)
    }

    /// The value as `->>` gives it, which is `None` for null.
    pub fn to_pg_text(&self, dict: &JsonKeyDict) -> Option<String> {
        match self.tag() {
            DjbTag::Null => None,
            DjbTag::String => self.as_str().map(str::to_owned),
            _ => Some(self.to_json_string(dict)),
        }
    }

    pub fn to_json_string(&self, dict: &JsonKeyDict) -> String {
        let mut out = String::new();
        dict.with_keys(|keys| self.write_json(keys, None, &mut out));
        out
    }

    pub fn to_json_pretty(&self, dict: &JsonKeyDict) -> String {
        let mut out = String::new();
        dict.with_keys(|keys| self.write_json(keys, Some(0), &mut out));
        out
    }

    /// The members of an object in PostgreSQL's order: short keys first.
    pub fn sorted_entries(&self, dict: &JsonKeyDict) -> Vec<(String, DjbRef<'a>)> {
        dict.with_keys(|keys| self.entries_with(keys).into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }

    fn entries_with<'k>(&self, keys: &'k [String]) -> Vec<(&'k str, DjbRef<'a>)> {
        let mut entries = Vec::with_capacity(self.object_len().unwrap_or(0));
        entries.extend(self.object_entries().into_iter().flatten().map(|(k, v)| (keys.get(k as usize).map_or("", String::as_str), v)));
        entries.sort_by(|(a, _), (b, _)| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        entries
    }

    /// `indent` is the depth if every member gets its own line.
    fn write_json(&self, keys: &[String], indent: Option<usize>, out: &mut String) {
        let separate = |out: &mut String, first: bool, depth: usize| {
            if !first {
                out.push_str(if indent.is_some() { "," } else { ", " });
            }
            if indent.is_some() {
                out.push('\n');
                out.extend(std::iter::repeat_n("    ", depth));
            }
        };
        let depth = indent.unwrap_or(0);
        let inner = indent.map(|n| n + 1);
        match self.tag() {
            DjbTag::Null => out.push_str("null"),
            DjbTag::False => out.push_str("false"),
            DjbTag::True => out.push_str("true"),
            DjbTag::Int64 | DjbTag::Float64 => out.push_str(&self.number_text().unwrap_or_default()),
            DjbTag::String => push_json_string(self.as_str().unwrap_or(""), out),
            DjbTag::Array => {
                out.push('[');
                for (i, item) in self.array_iter().into_iter().flatten().enumerate() {
                    separate(out, i == 0, depth + 1);
                    item.write_json(keys, inner, out);
                }
                separate(out, true, depth);
                out.push(']');
            }
            DjbTag::Object => {
                out.push('{');
                for (i, (key, value)) in self.entries_with(keys).into_iter().enumerate() {
                    separate(out, i == 0, depth + 1);
                    push_json_string(key, out);
                    out.push_str(": ");
                    value.write_json(keys, inner, out);
                }
                separate(out, true, depth);
                out.push('}');
            }
        }
    }
}

/// Appends a text as a JSON string.
pub fn push_json_string(s: &str, out: &mut String) {
    out.push('"');
    if !s.bytes().any(|b| b < 0x20 || b == b'"' || b == b'\\') {
        out.push_str(s);
        out.push('"');
        return;
    }
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

pub struct ObjectEntriesIter<'a> {
    data: &'a [u8],
    compact: bool,
    idx: usize,
    count: usize,
}

impl<'a> Iterator for ObjectEntriesIter<'a> {
    type Item = (KeyId, DjbRef<'a>);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.idx >= self.count {
            return None;
        }
        let i = self.idx;
        self.idx += 1;
        if self.compact {
            let pos = 4 + i * 4;
            let kid = u16::from_le_bytes(self.data[pos..pos + 2].try_into().unwrap()) as KeyId;
            let off = u16::from_le_bytes(self.data[pos + 2..pos + 4].try_into().unwrap()) as usize;
            Some((kid, DjbRef { data: &self.data[off..] }))
        } else {
            let pos = 9 + i * 8;
            let kid = u32::from_le_bytes(self.data[pos..pos + 4].try_into().unwrap());
            let off = u32::from_le_bytes(self.data[pos + 4..pos + 8].try_into().unwrap()) as usize;
            Some((kid, DjbRef { data: &self.data[off..] }))
        }
    }
}

pub struct ArrayIter<'a> {
    data: &'a [u8],
    compact: bool,
    idx: usize,
    count: usize,
}

impl<'a> Iterator for ArrayIter<'a> {
    type Item = DjbRef<'a>;
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.idx >= self.count {
            return None;
        }
        let i = self.idx;
        self.idx += 1;
        let off = if self.compact {
            let pos = 4 + i * 2;
            u16::from_le_bytes(self.data[pos..pos + 2].try_into().unwrap()) as usize
        } else {
            let pos = 9 + i * 4;
            u32::from_le_bytes(self.data[pos..pos + 4].try_into().unwrap()) as usize
        };
        Some(DjbRef {
            data: &self.data[off..],
        })
    }
}
