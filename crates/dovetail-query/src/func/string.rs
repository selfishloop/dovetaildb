use dovetail_common::{DovetailError, Result, Value};

use super::{hash, Args, Def, SetDef};
use crate::array::Array;
use crate::regex::fold_char;
use crate::text::push_hex;

fn text(s: impl Into<String>) -> Result<Value> {
    Ok(Value::Text(s.into()))
}

fn int(n: usize) -> Result<Value> {
    Ok(Value::Int64(n as i64))
}

/// The most bytes that a function may give, as in PostgreSQL.
const MAX_SIZE: usize = 1 << 30;

pub fn check_size(bytes: usize) -> Result<()> {
    if bytes >= MAX_SIZE {
        return Err(DovetailError::sql("54000", "requested length too large"));
    }
    Ok(())
}

/// Start and end of `substring(x, from, count)` in characters or bytes.
fn slice_bounds(from: i64, count: Option<i64>) -> Result<(usize, usize)> {
    if count.is_some_and(|n| n < 0) {
        return Err(DovetailError::sql("22011", "negative substring length not allowed"));
    }
    let end = count.map_or(i64::MAX, |n| from.saturating_add(n));
    let start = from.max(1) - 1;
    Ok((start as usize, (end.max(1) - 1).max(start) as usize))
}

fn char_slice(s: &str, start: usize, end: usize) -> &str {
    if s.is_ascii() {
        return &s[start.min(s.len())..end.min(s.len())];
    }
    let mut ends = s.char_indices().map(|(i, _)| i).chain([s.len()]);
    let from = ends.nth(start).unwrap_or(s.len());
    let to = if end > start { ends.nth(end - start - 1).unwrap_or(s.len()) } else { from };
    &s[from..to]
}

fn substring(a: &Args) -> Result<Value> {
    let (start, end) = slice_bounds(a.int(1)?, if a.len() > 2 { Some(a.int(2)?) } else { None })?;
    text(char_slice(a.text(0)?, start, end))
}

fn byte_substring(a: &Args) -> Result<Value> {
    let (start, end) = slice_bounds(a.int(1)?, if a.len() > 2 { Some(a.int(2)?) } else { None })?;
    let bytes = a.bytes(0)?;
    Ok(Value::Blob(bytes[start.min(bytes.len())..end.min(bytes.len())].to_vec()))
}

/// The number of characters for `left` and `right`, where a negative one counts from the other end.
fn side_count(s: &str, n: i64) -> usize {
    match n {
        0.. => n as usize,
        _ => (s.chars().count() as i64 + n).max(0) as usize,
    }
}

fn trim(a: &Args, left: bool, right: bool) -> Result<Value> {
    let mut s = a.text(0)?;
    let set = if a.len() > 1 { a.text(1)? } else { " " };
    if left {
        s = s.trim_start_matches(|c| set.contains(c));
    }
    if right {
        s = s.trim_end_matches(|c| set.contains(c));
    }
    text(s)
}

fn pad(a: &Args, left: bool) -> Result<Value> {
    let s = a.text(0)?;
    let length = a.int(1)?.max(0) as usize;
    let fill = if a.len() > 2 { a.text(2)? } else { " " };
    check_size(length.saturating_mul(4))?;
    let have = s.chars().count();
    if have >= length || fill.is_empty() {
        return text(char_slice(s, 0, length));
    }
    let fill: String = fill.chars().cycle().take(length - have).collect();
    text(if left { fill + s } else { s.to_owned() + &fill })
}

fn initcap(s: &str) -> String {
    let mut in_word = false;
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if in_word {
            out.push(fold_char(c));
        } else {
            out.extend(c.to_uppercase());
        }
        in_word = c.is_alphanumeric();
    }
    out
}

/// Lower case, where `İ` becomes a plain `i`.
fn lower(s: &str) -> String {
    if s.contains('İ') { s.replace('İ', "i").to_lowercase() } else { s.to_lowercase() }
}

/// Upper case without the letters whose upper case has several characters, such as `ß`.
fn upper(s: &str) -> String {
    let one = |c: char| {
        let mut up = c.to_uppercase();
        match (up.next(), up.next()) {
            (Some(u), None) => u,
            _ => c,
        }
    };
    if s.is_ascii() { s.to_ascii_uppercase() } else { s.chars().map(one).collect() }
}

fn split_part(a: &Args) -> Result<Value> {
    let (s, separator, n) = (a.text(0)?, a.text(1)?, a.int(2)?);
    if n == 0 {
        return Err(DovetailError::sql("22023", "field position must not be zero"));
    }
    if separator.is_empty() {
        return text(if n == 1 || n == -1 { s } else { "" });
    }
    let index = n.unsigned_abs() as usize - 1;
    text(if n > 0 { s.split(separator).nth(index) } else { s.rsplit(separator).nth(index) }.unwrap_or(""))
}

/// The parts of a text. Without a separator every character is one.
fn split(a: &Args) -> Result<Vec<Value>> {
    let s = a.text(0)?;
    if s.is_empty() {
        return Ok(vec![]);
    }
    let parts: Vec<String> = match a.is_null(1) {
        true => s.chars().map(String::from).collect(),
        false if a.text(1)?.is_empty() => vec![s.into()],
        false => s.split(a.text(1)?).map(String::from).collect(),
    };
    let null = if a.is_null(2) { None } else { Some(a.text(2)?) };
    Ok(parts.into_iter().map(|p| if Some(p.as_str()) == null { Value::Null } else { Value::Text(p) }).collect())
}

pub fn quote_ident(s: &str) -> String {
    let plain = s.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$')
        && !dovetail_sql::is_reserved(s);
    if plain { s.into() } else { format!("\"{}\"", s.replace('"', "\"\"")) }
}

pub fn quote_literal(s: &str) -> String {
    let quoted = format!("'{}'", s.replace('\'', "''").replace('\\', "\\\\"));
    if s.contains('\\') { format!("E{quoted}") } else { quoted }
}

fn format(a: &Args) -> Result<Value> {
    if a.is_null(0) {
        return Ok(Value::Null);
    }
    let too_few = || DovetailError::sql("22023", "too few arguments for format()");
    let mut out = String::new();
    let mut chars = a.text(0)?.chars().peekable();
    let mut next = 1;
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        if chars.next_if_eq(&'%').is_some() {
            out.push('%');
            continue;
        }
        let digits = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
            let mut n = None;
            while let Some(d) = chars.peek().and_then(|c| c.to_digit(10)) {
                n = Some((n.unwrap_or(0usize) * 10 + d as usize).min(MAX_SIZE));
                chars.next();
            }
            n
        };
        let mut position = None;
        let mut left = false;
        let mut width = digits(&mut chars);
        if chars.next_if_eq(&'$').is_some() {
            position = width.take();
            if position == Some(0) {
                return Err(DovetailError::sql("22023", "format specifies argument 0, but arguments are numbered from 1"));
            }
        }
        while chars.next_if_eq(&'-').is_some() {
            left = true;
        }
        if chars.next_if_eq(&'*').is_some() {
            let n = a.show(Some(next).filter(|n| *n < a.len()).ok_or_else(too_few)?).parse::<i64>().unwrap_or(0);
            next += 1;
            left |= n < 0;
            width = Some(n.unsigned_abs() as usize);
        } else {
            width = width.or_else(|| digits(&mut chars));
        }
        let kind = chars.next().ok_or_else(|| DovetailError::sql("22023", "unterminated format() type specifier"))?;
        let i = position.unwrap_or(next);
        next = i + 1;
        if i >= a.len() {
            return Err(too_few());
        }
        let null = a.is_null(i);
        let shown = match kind {
            's' if null => String::new(),
            's' => a.show(i),
            'I' if null => return Err(DovetailError::sql("22004", "null values cannot be formatted as an SQL identifier")),
            'I' => quote_ident(&a.show(i)),
            'L' if null => "NULL".into(),
            'L' => quote_literal(&a.show(i)),
            other => {
                let message = format!("unrecognized format() type specifier \"{other}\"");
                return Err(DovetailError::sql("22023", message));
            }
        };
        let missing = width.unwrap_or(0).saturating_sub(shown.chars().count());
        check_size(out.len() + missing)?;
        let blanks = " ".repeat(missing);
        out.push_str(&if left { shown + &blanks } else { blanks + &shown });
    }
    text(out)
}

fn encoding_error(name: &str) -> DovetailError {
    DovetailError::sql("22023", format!("unrecognized encoding: \"{name}\""))
}

fn check_utf8(name: &str) -> Result<()> {
    match name.to_ascii_lowercase().replace(['-', '_'], "").as_str() {
        "utf8" | "unicode" => Ok(()),
        _ => Err(DovetailError::unsupported(format!("encoding {name}"))),
    }
}

fn encode(a: &Args) -> Result<Value> {
    let bytes = a.bytes(0)?;
    match a.text(1)?.to_ascii_lowercase().as_str() {
        "hex" => {
            let mut out = String::new();
            push_hex(bytes, &mut out);
            text(out)
        }
        "base64" => text(hash::to_base64(bytes)),
        "escape" => {
            let mut out = String::new();
            for b in bytes {
                match b {
                    b'\\' => out.push_str("\\\\"),
                    0 | 0x80.. => out.push_str(&format!("\\{b:03o}")),
                    b => out.push(*b as char),
                }
            }
            text(out)
        }
        other => Err(encoding_error(other)),
    }
}

fn decode(a: &Args) -> Result<Value> {
    let s = a.text(0)?;
    Ok(Value::Blob(match a.text(1)?.to_ascii_lowercase().as_str() {
        "hex" => return crate::cast::parse_plain(&format!("\\x{s}"), &dovetail_common::SqlType::Bytea),
        "base64" => {
            hash::from_base64(s).ok_or_else(|| DovetailError::sql("22023", "invalid base64 end sequence"))?
        }
        "escape" => return crate::cast::parse_plain(s, &dovetail_common::SqlType::Bytea),
        other => return Err(encoding_error(other)),
    }))
}

fn digest(a: &Args, hash: fn(&[u8]) -> Vec<u8>) -> Result<Value> {
    Ok(Value::Blob(hash(a.bytes(0)?)))
}

fn md5(bytes: &[u8]) -> Result<Value> {
    let mut out = String::new();
    push_hex(&hash::md5(bytes), &mut out);
    text(out)
}

/// The number in `radix`, a negative one as the bits of its type.
fn in_radix(a: &Args, bits: u32) -> Result<Value> {
    let n = a.int(0)?;
    let mut n = if a.types[0] == dovetail_common::SqlType::Int4 { n as u32 as u64 } else { n as u64 };
    let mut digits = vec![];
    loop {
        digits.push(char::from_digit(n as u32 & ((1 << bits) - 1), 16).unwrap());
        n >>= bits;
        if n == 0 {
            break;
        }
    }
    text(digits.iter().rev().collect::<String>())
}

fn unistr(s: &str) -> Result<Value> {
    let invalid = || DovetailError::sql("42601", "invalid Unicode escape");
    let mut out = String::new();
    let mut rest = s;
    while let Some(at) = rest.find('\\') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        if let Some(r) = rest.strip_prefix('\\') {
            out.push('\\');
            rest = r;
            continue;
        }
        let (skip, digits) = match rest.as_bytes().first() {
            Some(b'+') => (1, 6),
            Some(b'u') => (1, 4),
            Some(b'U') => (1, 8),
            _ => (0, 4),
        };
        let code = rest.get(skip..skip + digits).and_then(|d| u32::from_str_radix(d, 16).ok());
        out.push(code.and_then(char::from_u32).ok_or_else(invalid)?);
        rest = &rest[skip + digits..];
    }
    text(out + rest)
}

fn concat(a: &Args, from: usize, separator: &str) -> Result<Value> {
    let parts: Vec<String> = (from..a.len()).filter(|&i| !a.is_null(i)).map(|i| a.show(i)).collect();
    text(parts.join(separator))
}

pub const FUNCTIONS: &[Def] = &[
    ("||", "text,text;text,anynonarray;anynonarray,text", "text", |a| text(a.show(0) + &a.show(1))),
    ("||", "bytea,bytea", "bytea", |a| Ok(Value::Blob([a.bytes(0)?, a.bytes(1)?].concat()))),
    ("length", "text", "int4", |a| int(a.text(0)?.chars().count())),
    ("length", "bytea", "int4", |a| int(a.bytes(0)?.len())),
    ("length", "bytea,name", "int4", |a| {
        check_utf8(a.text(1)?)?;
        let s = std::str::from_utf8(a.bytes(0)?);
        int(s.map_err(|_| DovetailError::sql("22021", "invalid byte sequence for encoding \"UTF8\""))?.chars().count())
    }),
    ("char_length", "text", "int4", |a| int(a.text(0)?.chars().count())),
    ("character_length", "text", "int4", |a| int(a.text(0)?.chars().count())),
    ("octet_length", "text", "int4", |a| int(a.text(0)?.len())),
    ("octet_length", "bytea", "int4", |a| int(a.bytes(0)?.len())),
    ("bit_length", "text", "int4", |a| int(a.text(0)?.len() * 8)),
    ("bit_length", "bytea", "int4", |a| int(a.bytes(0)?.len() * 8)),
    ("upper", "text", "text", |a| text(upper(a.text(0)?))),
    ("lower", "text", "text", |a| text(lower(a.text(0)?))),
    ("casefold", "text", "text", |a| text(lower(a.text(0)?))),
    ("initcap", "text", "text", |a| text(initcap(a.text(0)?))),
    ("?~concat", "variadic any", "text", |a| concat(a, 0, "")),
    ("?~concat_ws", "text,variadic any", "text", |a| match a.is_null(0) {
        true => Ok(Value::Null),
        false => concat(a, 1, a.text(0)?),
    }),
    ("substr", "text,int4;text,int4,int4", "text", substring),
    ("substring", "text,int4;text,int4,int4", "text", substring),
    ("substr", "bytea,int4;bytea,int4,int4", "bytea", byte_substring),
    ("substring", "bytea,int4;bytea,int4,int4", "bytea", byte_substring),
    ("strpos", "text,text", "int4", |a| {
        let s = a.text(0)?;
        int(s.find(a.text(1)?).map_or(0, |at| s[..at].chars().count() + 1))
    }),
    ("btrim", "text;text,text", "text", |a| trim(a, true, true)),
    ("ltrim", "text;text,text", "text", |a| trim(a, true, false)),
    ("rtrim", "text;text,text", "text", |a| trim(a, false, true)),
    ("left", "text,int4", "text", |a| text(char_slice(a.text(0)?, 0, side_count(a.text(0)?, a.int(1)?)))),
    ("right", "text,int4", "text", |a| {
        let s = a.text(0)?;
        let length = s.chars().count();
        text(char_slice(s, length.saturating_sub(side_count(s, a.int(1)?)), length))
    }),
    ("lpad", "text,int4;text,int4,text", "text", |a| pad(a, true)),
    ("rpad", "text,int4;text,int4,text", "text", |a| pad(a, false)),
    ("repeat", "text,int4", "text", |a| {
        let count = a.int(1)?.max(0) as usize;
        check_size(a.text(0)?.len().saturating_mul(count))?;
        text(a.text(0)?.repeat(count))
    }),
    ("reverse", "text", "text", |a| text(a.text(0)?.chars().rev().collect::<String>())),
    ("replace", "text,text,text", "text", |a| {
        let (s, from, to) = (a.text(0)?, a.text(1)?, a.text(2)?);
        if from.is_empty() {
            return text(s);
        }
        if to.len() > from.len() {
            check_size(s.len() / from.len() * to.len() + s.len())?;
        }
        text(s.replace(from, to))
    }),
    ("translate", "text,text,text", "text", |a| {
        let (from, to): (Vec<char>, Vec<char>) = (a.text(1)?.chars().collect(), a.text(2)?.chars().collect());
        let change = |c| match from.iter().position(|f| *f == c) {
            Some(i) => to.get(i).copied(),
            None => Some(c),
        };
        text(a.text(0)?.chars().filter_map(change).collect::<String>())
    }),
    ("overlay", "text,text,int4;text,text,int4,int4", "text", |a| {
        let (s, new, from) = (a.text(0)?, a.text(1)?, a.int(2)?);
        let count = if a.len() > 3 { a.int(3)? } else { new.chars().count() as i64 };
        if from <= 0 {
            return Err(DovetailError::sql("22011", "negative substring length not allowed"));
        }
        let end = (from - 1).saturating_add(count).max(0) as usize;
        text(format!("{}{new}{}", char_slice(s, 0, from as usize - 1), char_slice(s, end, usize::MAX)))
    }),
    ("split_part", "text,text,int4", "text", split_part),
    ("?string_to_array", "text,text;text,text,text", "text[]", |a| match a.is_null(0) {
        true => Ok(Value::Null),
        false => Ok(Array::from_items(split(a)?).into_value()),
    }),
    ("starts_with", "text,text", "bool", |a| Ok(Value::Bool(a.text(0)?.starts_with(a.text(1)?)))),
    ("^@", "text,text", "bool", |a| Ok(Value::Bool(a.text(0)?.starts_with(a.text(1)?)))),
    ("ascii", "text", "int4", |a| Ok(Value::Int64(a.text(0)?.chars().next().map_or(0, |c| c as i64)))),
    ("chr", "int4", "text", |a| {
        let n = a.int(0)?;
        if n == 0 {
            return Err(DovetailError::sql("54000", "null character not permitted"));
        }
        let c = u32::try_from(n).ok().and_then(char::from_u32);
        text(c.ok_or_else(|| DovetailError::sql("54000", format!("requested character too large for encoding: {n}")))?)
    }),
    ("?~format", "text;text,variadic any", "text", format),
    ("quote_ident", "text", "text", |a| text(quote_ident(a.text(0)?))),
    ("quote_literal", "text", "text", |a| text(quote_literal(a.text(0)?))),
    ("~quote_literal", "anyelement", "text", |a| text(quote_literal(&a.show(0)))),
    ("?quote_nullable", "text", "text", |a| text(if a.is_null(0) { "NULL".into() } else { quote_literal(a.text(0)?) })),
    ("?~quote_nullable", "anyelement", "text", |a| {
        text(if a.is_null(0) { "NULL".into() } else { quote_literal(&a.show(0)) })
    }),
    ("md5", "text", "text", |a| md5(a.text(0)?.as_bytes())),
    ("md5", "bytea", "text", |a| md5(a.bytes(0)?)),
    ("sha224", "bytea", "bytea", |a| digest(a, hash::sha224)),
    ("sha256", "bytea", "bytea", |a| digest(a, hash::sha256)),
    ("sha384", "bytea", "bytea", |a| digest(a, hash::sha384)),
    ("sha512", "bytea", "bytea", |a| digest(a, hash::sha512)),
    ("encode", "bytea,text", "text", encode),
    ("decode", "text,text", "bytea", decode),
    ("convert_from", "bytea,name", "text", |a| {
        check_utf8(a.text(1)?)?;
        match std::str::from_utf8(a.bytes(0)?) {
            Ok(s) if !s.contains('\0') => text(s),
            _ => Err(DovetailError::sql("22021", "invalid byte sequence for encoding \"UTF8\"")),
        }
    }),
    ("convert_to", "text,name", "bytea", |a| {
        check_utf8(a.text(1)?)?;
        Ok(Value::Blob(a.text(0)?.as_bytes().to_vec()))
    }),
    ("to_hex", "int4;int8", "text", |a| in_radix(a, 4)),
    ("to_oct", "int4;int8", "text", |a| in_radix(a, 3)),
    ("to_bin", "int4;int8", "text", |a| in_radix(a, 1)),
    ("unistr", "text", "text", |a| unistr(a.text(0)?)),
    ("normalize", "text;text,text", "text", |a| match a.text(0)? {
        // Characters below U+0300 are already in the composed form.
        s if s.chars().all(|c| c < '\u{300}') && (a.len() == 1 || a.text(1)? == "NFC" || s.is_ascii()) => text(s),
        _ => Err(DovetailError::unsupported("normalize() of this text")),
    }),
    ("get_byte", "bytea,int4", "int4", |a| match a.bytes(0)?.get(a.int(1)?.max(-1) as usize) {
        Some(b) => Ok(Value::Int64(*b as i64)),
        None => Err(DovetailError::sql("2202E", format!("index {} out of valid range", a.int(1)?))),
    }),
];

pub const SETS: &[SetDef] = &[("?string_to_table", "text,text;text,text,text", "string_to_table text", |a, emit| {
    if a.is_null(0) {
        return Ok(());
    }
    for part in split(a)? {
        if !emit(vec![part])? {
            break;
        }
    }
    Ok(())
})];
