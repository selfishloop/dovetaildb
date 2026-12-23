use std::collections::BTreeMap;

use dovetail_common::{DovetailError, Result};

use crate::dict::{JsonKeyDict, KeyId};
use crate::value::JsonValue;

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

/// Encodes a `JsonValue` into compact Dovetail JSON Binary (`DJB`) using `dict` for key interning.
pub fn encode_djb(val: &JsonValue, dict: &JsonKeyDict) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    encode_djb_into(val, dict, &mut out);
    out
}

pub fn encode_djb_into(val: &JsonValue, dict: &JsonKeyDict, out: &mut Vec<u8>) {
    match val {
        JsonValue::Null => out.push(WIRE_NULL),
        JsonValue::Bool(false) => out.push(WIRE_FALSE),
        JsonValue::Bool(true) => out.push(WIRE_TRUE),
        JsonValue::Int(n) => encode_int_compact(*n, out),
        JsonValue::Float(f) => {
            out.push(WIRE_FLOAT64);
            out.extend_from_slice(&f.to_le_bytes());
        }
        JsonValue::String(s) => encode_str_compact(s.as_bytes(), out),
        JsonValue::Array(items) => {
            let start = out.len();
            let mut offsets: Vec<usize> = Vec::with_capacity(items.len());
            for item in items {
                offsets.push(out.len() - start);
                encode_djb_into(item, dict, out);
            }
            close_array(out, start, offsets.into_iter());
        }
        JsonValue::Object(map) => {
            let mut keyed: Vec<(KeyId, &JsonValue)> = Vec::with_capacity(map.len());
            for (k, v) in map {
                keyed.push((dict.intern(k), v));
            }
            keyed.sort_unstable_by_key(|(kid, _)| *kid);

            let start = out.len();
            let mut entries: Vec<(KeyId, usize)> = Vec::with_capacity(keyed.len());
            for (kid, v) in keyed {
                entries.push((kid, out.len() - start));
                encode_djb_into(v, dict, out);
            }
            close_object(out, start, &entries);
        }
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

// ============================================================================
// Direct Streaming JSON -> DJB Parser (ZERO BTreeMap / ZERO key String allocs!)
// ============================================================================

/// Parses a JSON string directly into compact `DJB` binary bytes without constructing
/// an intermediate `JsonValue` / `BTreeMap` AST (eliminates ~95% of heap allocations!).
pub fn parse_json_to_djb(json_text: &str, dict: &JsonKeyDict) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(json_text.len());
    let mut p = DirectDjbParser {
        bytes: json_text.as_bytes(),
        pos: 0,
        dict,
        open: Vec::with_capacity(16),
    };
    p.skip_ws();
    match p.parse_value_into(&mut out, 0) {
        Ok(true) => {
            p.skip_ws();
            if p.pos != p.bytes.len() {
                return Err(DovetailError::InvalidArgument(format!(
                    "Trailing characters in JSON at byte {}",
                    p.pos
                )));
            }
            Ok(out)
        }
        // Fallback to full AST parser only if a string contained escape sequences (\u, \n, etc.)
        Ok(false) => {
            let val = JsonValue::parse(json_text)?;
            Ok(encode_djb(&val, dict))
        }
        Err(e) => Err(e),
    }
}

struct DirectDjbParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    dict: &'a JsonKeyDict,
    /// Entries of the objects and arrays being parsed, the innermost last. Arrays have no keys.
    open: Vec<(KeyId, usize)>,
}

impl<'a> DirectDjbParser<'a> {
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

    /// Returns `Ok(true)` if encoded directly, `Ok(false)` to request AST fallback (escapes).
    fn parse_value_into(&mut self, out: &mut Vec<u8>, depth: usize) -> Result<bool> {
        if depth > 128 {
            return Err(DovetailError::InvalidArgument(
                "JSON nesting depth limit exceeded".into(),
            ));
        }
        self.skip_ws();
        let b = self
            .peek()
            .ok_or_else(|| DovetailError::InvalidArgument("Unexpected EOF in JSON".into()))?;
        match b {
            b'n' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") {
                    self.pos += 4;
                    out.push(WIRE_NULL);
                    Ok(true)
                } else {
                    Err(DovetailError::InvalidArgument("Invalid JSON literal".into()))
                }
            }
            b't' => {
                if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") {
                    self.pos += 4;
                    out.push(WIRE_TRUE);
                    Ok(true)
                } else {
                    Err(DovetailError::InvalidArgument("Invalid JSON literal".into()))
                }
            }
            b'f' => {
                if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") {
                    self.pos += 5;
                    out.push(WIRE_FALSE);
                    Ok(true)
                } else {
                    Err(DovetailError::InvalidArgument("Invalid JSON literal".into()))
                }
            }
            b'"' => match self.parse_unescaped_str_slice()? {
                Some(s) => {
                    encode_str_compact(s.as_bytes(), out);
                    Ok(true)
                }
                None => Ok(false),
            },
            b'-' | b'0'..=b'9' => {
                self.parse_number_into(out)?;
                Ok(true)
            }
            b'[' => self.parse_array_into(out, depth + 1),
            b'{' => self.parse_object_into(out, depth + 1),
            other => Err(DovetailError::InvalidArgument(format!(
                "Unexpected byte '{}' at JSON offset {}",
                other as char, self.pos
            ))),
        }
    }

    /// Scans a JSON string zero-copy if it contains no backslash escapes. Returns `Ok(None)` if escaped.
    #[inline]
    fn parse_unescaped_str_slice(&mut self) -> Result<Option<&'a str>> {
        self.pos += 1; // skip opening '"'
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| {
                    DovetailError::InvalidArgument("Invalid UTF-8 in JSON string".into())
                })?;
                self.pos += 1;
                return Ok(Some(s));
            }
            if b == b'\\' || b < 0x20 {
                return Ok(None);
            }
            self.pos += 1;
        }
        Err(DovetailError::InvalidArgument(
            "Unterminated JSON string".into(),
        ))
    }

    #[inline]
    fn parse_number_into(&mut self, out: &mut Vec<u8>) -> Result<()> {
        let start = self.pos;
        let mut is_float = false;
        let neg = if self.peek() == Some(b'-') {
            self.pos += 1;
            true
        } else {
            false
        };
        let digits_start = self.pos;
        let mut acc: i64 = 0;
        let mut overflow = false;
        while let Some(b @ b'0'..=b'9') = self.peek() {
            let d = (b - b'0') as i64;
            if !overflow {
                match acc.checked_mul(10).and_then(|v| v.checked_add(d)) {
                    Some(v) => acc = v,
                    None => overflow = true,
                }
            }
            self.pos += 1;
        }
        if self.pos == digits_start {
            return Err(DovetailError::InvalidArgument("Invalid JSON number".into()));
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
        if !is_float && !overflow {
            let val = if neg { -acc } else { acc };
            encode_int_compact(val, out);
            return Ok(());
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| DovetailError::InvalidArgument("Invalid JSON number".into()))?;
        if !is_float {
            if let Ok(i) = s.parse::<i64>() {
                encode_int_compact(i, out);
                return Ok(());
            }
        }
        let f = s
            .parse::<f64>()
            .map_err(|_| DovetailError::InvalidArgument(format!("Invalid JSON number '{}'", s)))?;
        out.push(WIRE_FLOAT64);
        out.extend_from_slice(&f.to_le_bytes());
        Ok(())
    }

    fn parse_array_into(&mut self, out: &mut Vec<u8>, depth: usize) -> Result<bool> {
        self.pos += 1; // skip '['
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            close_array(out, out.len(), [].into_iter());
            return Ok(true);
        }
        let (start, first) = (out.len(), self.open.len());
        loop {
            self.open.push((0, out.len() - start));
            if !self.parse_value_into(out, depth)? {
                return Ok(false);
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    close_array(out, start, self.open[first..].iter().map(|&(_, offset)| offset));
                    self.open.truncate(first);
                    return Ok(true);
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

    fn parse_object_into(&mut self, out: &mut Vec<u8>, depth: usize) -> Result<bool> {
        self.pos += 1; // skip '{'
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            close_object(out, out.len(), &[]);
            return Ok(true);
        }

        let (start, first) = (out.len(), self.open.len());
        let mut has_dups = false;

        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                return Err(DovetailError::InvalidArgument(format!(
                    "Expected string key in JSON object at offset {}",
                    self.pos
                )));
            }
            let Some(key_str) = self.parse_unescaped_str_slice()? else {
                return Ok(false);
            };
            let previous = self.open[first..].last().map(|(k, _)| *k);
            let kid = self.dict.intern_after(previous, key_str);

            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(DovetailError::InvalidArgument(format!(
                    "Expected ':' after key in JSON object at offset {}",
                    self.pos
                )));
            }
            self.pos += 1;

            let val_off = out.len() - start;
            if !self.parse_value_into(out, depth)? {
                return Ok(false);
            }
            // Track insertion order so duplicate keys keep the last value (PostgreSQL jsonb semantics)
            if self.open[first..].iter().any(|(k, _)| *k == kid) {
                has_dups = true;
            }
            self.open.push((kid, val_off));

            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    if has_dups {
                        // Keep only the last occurrence of each KeyId
                        let mut deduped: Vec<(KeyId, usize)> = Vec::new();
                        for (k, off) in self.open.drain(first..) {
                            if let Some(slot) = deduped.iter_mut().find(|(ek, _)| *ek == k) {
                                slot.1 = off;
                            } else {
                                deduped.push((k, off));
                            }
                        }
                        self.open.append(&mut deduped);
                    }
                    let entries = &mut self.open[first..];
                    entries.sort_unstable_by_key(|(k, _)| *k);
                    close_object(out, start, entries);
                    self.open.truncate(first);
                    return Ok(true);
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
        if data.is_empty() || data[0] > WIRE_OBJ16 {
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
            WIRE_FLOAT64 => DjbTag::Float64,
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
            _ => None,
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

    pub fn to_pg_text(&self, dict: &JsonKeyDict) -> Option<String> {
        match self.tag() {
            DjbTag::Null => None,
            DjbTag::False => Some("false".into()),
            DjbTag::True => Some("true".into()),
            DjbTag::Int64 => Some(self.as_i64().unwrap().to_string()),
            DjbTag::Float64 => Some(self.as_f64().unwrap().to_string()),
            DjbTag::String => Some(self.as_str().unwrap().to_owned()),
            DjbTag::Array | DjbTag::Object => Some(self.to_owned_value(dict).to_json_string()),
        }
    }

    pub fn to_owned_value(&self, dict: &JsonKeyDict) -> JsonValue {
        match self.tag() {
            DjbTag::Null => JsonValue::Null,
            DjbTag::False => JsonValue::Bool(false),
            DjbTag::True => JsonValue::Bool(true),
            DjbTag::Int64 => JsonValue::Int(self.as_i64().unwrap()),
            DjbTag::Float64 => JsonValue::Float(self.as_f64().unwrap()),
            DjbTag::String => JsonValue::String(self.as_str().unwrap().to_owned()),
            DjbTag::Array => {
                let items = self
                    .array_iter()
                    .unwrap()
                    .map(|e| e.to_owned_value(dict))
                    .collect();
                JsonValue::Array(items)
            }
            DjbTag::Object => {
                let mut map = BTreeMap::new();
                for (kid, val) in self.object_entries().unwrap() {
                    let key = dict
                        .resolve(kid)
                        .unwrap_or_else(|| format!("__unknown_{}", kid));
                    map.insert(key, val.to_owned_value(dict));
                }
                JsonValue::Object(map)
            }
        }
    }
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
