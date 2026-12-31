//! Which types can become which others, and how.

use dovetail_common::datetime::{check_date, now_micros, round_micros, Local, INFINITY, MICROS_PER_DAY, NEG_INFINITY};
use dovetail_common::timezone::Zone;
use dovetail_common::{parse_uuid_str, Decimal, DovetailError, Interval, Result, SqlType, Value};
use dovetail_json::{json_text_kind, parse_json_to_djb, DjbRef, DjbTag, JsonKeyDict};

use crate::array::Array;
use crate::text::to_text;

/// What casts need to know about the database.
pub trait Names {
    fn dict(&self) -> &JsonKeyDict;
    /// The name of the table, type and so on with this number.
    fn name_of(&self, ty: &SqlType, oid: i64) -> String;
    fn oid_of(&self, ty: &SqlType, name: &str) -> Result<i64>;
    /// The time zone of the session.
    fn zone(&self) -> &Zone {
        Zone::utc()
    }
    /// The time that the word `now` stands for.
    fn now(&self) -> i64 {
        now_micros()
    }
}

/// Knows only the keys of JSON objects.
pub struct Plain<'a>(pub &'a JsonKeyDict);

impl Names for Plain<'_> {
    fn dict(&self) -> &JsonKeyDict {
        self.0
    }

    fn name_of(&self, _: &SqlType, oid: i64) -> String {
        oid.to_string()
    }

    fn oid_of(&self, ty: &SqlType, name: &str) -> Result<i64> {
        Err(invalid(ty, name))
    }
}

/// Where a cast may happen, from everywhere to only where it is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CastKind {
    Implicit,
    /// Also where a value is stored in a column.
    Assignment,
    Explicit,
}

/// The kind of cast between two types, or `None` if there is none.
pub fn cast_kind(from: &SqlType, to: &SqlType) -> Option<CastKind> {
    use CastKind::*;
    use SqlType::*;
    let (from, to) = (from.base(), to.base());
    if from == to {
        return Some(Implicit);
    }
    let size = |t: &SqlType| [Int2, Int4, Int8, Numeric(None), Float4, Float8].iter().position(|x| x == t);
    if let (Some(a), Some(b)) = (size(&from), size(&to)) {
        return Some(if a < b { Implicit } else { Assignment });
    }
    Some(match (&from, &to) {
        (Unknown, _) => Implicit,
        (Array(a) | Vector(a), Array(b)) => return cast_kind(a, b),
        (f, t) if f.is_record() && t.is_record() => Implicit,
        (InternalChar, Text) => Implicit,
        (InternalChar, Int4) | (Int4, InternalChar) => Explicit,
        (Text | Varchar(_) | Char(_), InternalChar) => Assignment,
        (NodeTree, Text) => Implicit,
        (Varchar(_) | Char(_) | Name | Text, Varchar(_) | Char(_) | Text) => Implicit,
        (Text | Varchar(_), RegClass) => Implicit,
        (Text | Varchar(_) | Char(_), Name) => Implicit,
        (Bool, Int4) | (Int4, Bool) => Explicit,
        (Int2 | Int4 | Int8, Bytea) | (Bytea, Int2 | Int4 | Int8) => Explicit,
        (Int2 | Int4 | Int8, t) if t.is_oid() => Implicit,
        (f, Oid) if f.is_oid() => Implicit,
        (Oid, t) if t.is_oid() => Implicit,
        (f, Int4 | Int8) if f.is_oid() => Assignment,
        (Date, Timestamp(_) | TimestampTz(_)) | (Timestamp(_), TimestampTz(_)) | (Time(_), Interval) => Implicit,
        (Timestamp(_) | TimestampTz(_), Date | Time(_)) | (TimestampTz(_), Timestamp(_)) | (Interval, Time(_)) => Assignment,
        (Json, Jsonb) | (Jsonb, Json) => Assignment,
        (Jsonb, Bool | Int2 | Int4 | Int8 | Float4 | Float8 | Numeric(_)) => Explicit,
        (Void, Text) => Implicit,
        (_, Text | Varchar(_) | Char(_) | Name) => Assignment,
        (Text | Varchar(_) | Char(_) | Name, to) if !matches!(to, Unknown | Void) && !to.is_record() => Explicit,
        _ => return None,
    })
}

fn invalid(type_name: impl std::fmt::Display, text: &str) -> DovetailError {
    DovetailError::sql("22P02", format!("invalid input syntax for type {type_name}: \"{text}\""))
}

fn out_of_range(ty: &SqlType) -> DovetailError {
    DovetailError::sql("22003", format!("{ty} out of range"))
}

fn no_cast(from: &SqlType, to: &SqlType) -> DovetailError {
    DovetailError::sql("42846", format!("cannot cast type {from} to {to}"))
}

/// Checks that an integer fits into its type.
pub fn check_int(n: i128, ty: &SqlType) -> Result<Value> {
    let fits = match ty {
        SqlType::Int2 => i16::try_from(n).is_ok(),
        SqlType::Int4 => i32::try_from(n).is_ok(),
        SqlType::Int8 => i64::try_from(n).is_ok(),
        _ => u32::try_from(n).is_ok(),
    };
    if fits {
        Ok(Value::Int64(n as i64))
    } else {
        Err(out_of_range(ty))
    }
}

pub fn check_float(n: f64, ty: &SqlType) -> Result<Value> {
    if *ty == SqlType::Float4 {
        let narrow = n as f32;
        if (narrow.is_infinite() && n.is_finite()) || (narrow == 0.0 && n != 0.0) {
            return Err(DovetailError::sql("22003", format!("\"{}\" is out of range for type real", crate::text::float8(n))));
        }
        return Ok(Value::Float64(narrow as f64));
    }
    Ok(Value::Float64(n))
}

pub fn float_to_int(n: f64, ty: &SqlType) -> Result<Value> {
    let rounded = n.round_ties_even();
    // The largest `i64` is not a float, the next one above it is.
    if rounded.is_nan() || !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&rounded) {
        return Err(out_of_range(ty));
    }
    check_int(rounded as i128, ty)
}

/// Applies the length, precision or scale of `ty` to a value that already has its base type.
/// Values that are too long are cut off if the cast is explicit.
pub fn apply_modifier(value: Value, ty: &SqlType, explicit: bool) -> Result<Value> {
    Ok(match (value, ty) {
        (Value::Text(s), SqlType::Varchar(Some(n)) | SqlType::Char(Some(n))) => {
            let n = *n as usize;
            let pad = matches!(ty, SqlType::Char(_));
            // Most texts are short enough in bytes already.
            if s.len() <= n && !pad {
                return Ok(Value::Text(s));
            }
            let mut s = s;
            let length = s.chars().count();
            if length > n {
                let end = s.char_indices().nth(n).map_or(s.len(), |(at, _)| at);
                if !explicit && s[end..].contains(|c| c != ' ') {
                    let base = if pad { "character" } else { "character varying" };
                    return Err(DovetailError::sql("22001", format!("value too long for type {base}({n})")));
                }
                s.truncate(end);
            } else if pad {
                s.extend(std::iter::repeat_n(' ', n - length));
            }
            Value::Text(s)
        }
        (Value::Text(mut s), SqlType::Name) => {
            while s.len() > 63 {
                s.pop();
            }
            Value::Text(s)
        }
        (Value::Decimal(d), SqlType::Numeric(Some((precision, scale)))) => {
            let d = d.rescale(*scale as i32)?;
            let whole = d.digits().len() as i32 - d.scale();
            if d.is_infinite() || (d.signum() != 0 && whole > *precision as i32 - *scale as i32) {
                return Err(DovetailError::sql("22003", "numeric field overflow"));
            }
            Value::Decimal(d)
        }
        (Value::Timestamp(t), SqlType::Timestamp(Some(n))) => Value::Timestamp(round_micros(t, *n)),
        (Value::TimestampTz(t), SqlType::TimestampTz(Some(n))) => Value::TimestampTz(round_micros(t, *n)),
        (Value::Time(t), SqlType::Time(Some(n))) => Value::Time(round_micros(t, *n)),
        (value, _) => value,
    })
}

/// Converts a value. The cast must be one that [`cast_kind`] allows.
pub fn cast(value: Value, from: &SqlType, to: &SqlType, explicit: bool, names: &dyn Names) -> Result<Value> {
    use SqlType::*;
    // The most frequent ones first.
    match (&value, from, to) {
        (Value::Null, ..) | (Value::Int64(_), Int2 | Int4 | Int8, Int8) | (Value::Text(_), Text, Text) => return Ok(value),
        (Value::Int64(n), Int2 | Int4 | Int8, Int4) if i32::try_from(*n).is_ok() => return Ok(value),
        (Value::Int64(n), Int2 | Int4 | Int8, Float8) => return Ok(Value::Float64(*n as f64)),
        (Value::Int64(n), Int2 | Int4 | Int8, Numeric(None)) => return Ok(Value::Decimal(Decimal::from_i64(*n))),
        (Value::Decimal(d), Numeric(_), Float8) => {
            let n = d.to_f64();
            // Else it may be out of range.
            if n.is_finite() && n != 0.0 {
                return Ok(Value::Float64(n));
            }
        }
        _ => {}
    }
    if let (Array(from_item) | Vector(from_item), Array(to_item)) = (from, to) {
        if from_item == to_item {
            return Ok(value);
        }
        let Value::Array(bytes) = &value else { return Err(no_cast(from, to)) };
        let mut array = crate::array::Array::read(bytes, from_item)?;
        for item in &mut array.items {
            *item = cast(std::mem::replace(item, Value::Null), from_item, to_item, explicit, names)?;
        }
        return Ok(array.into_value());
    }
    let converted = match (value, to) {
        (value, _) if from.has_base_of(to) => value,
        (Value::Int64(n), Bytea) => {
            let size = if *from == Int2 { 2 } else if *from == Int4 { 4 } else { 8 };
            Value::Blob(n.to_be_bytes()[8 - size..].to_vec())
        }
        (Value::Blob(bytes), Int2 | Int4 | Int8) => {
            let size = if *to == Int2 { 2 } else if *to == Int4 { 4 } else { 8 };
            if bytes.len() > size {
                return Err(out_of_range(to));
            }
            let n = bytes.iter().fold(0u64, |n, b| n << 8 | *b as u64);
            Value::Int64(if size == 8 { n as i64 } else if size == 4 { n as i32 as i64 } else { n as i16 as i64 })
        }
        (Value::Bool(b), Int4) => Value::Int64(b as i64),
        (Value::Int64(n), InternalChar) => match i8::try_from(n) {
            Ok(n) => Value::Text(byte_text(n as u8)),
            Err(_) => return Err(DovetailError::sql("22003", "\"char\" out of range")),
        },
        (Value::Text(s), Int4) if *from == InternalChar => Value::Int64(text_byte(&s) as i8 as i64),
        (Value::Bool(b), t) if t.is_string() && *t != Name => Value::Text(b.to_string()),
        (Value::Int64(n), Bool) => Value::Bool(n != 0),
        (Value::Int64(n), t) if t.is_integer() || t.is_oid() => check_int(n as i128, t)?,
        (Value::Int64(n), t) if t.is_float() => check_float(n as f64, t)?,
        (Value::Int64(n), Numeric(_)) => Value::Decimal(Decimal::from_i64(n)),
        (Value::Float64(n), t) if t.is_integer() => float_to_int(n, t)?,
        (Value::Float64(n), t) if t.is_float() => check_float(n, t)?,
        (Value::Float64(n), Numeric(_)) => {
            // A `real` has only six digits.
            Value::Decimal(match from {
                Float4 => Decimal::parse_str(&format!("{n:.5e}"))?.normalize(),
                _ => Decimal::from_f64(n)?,
            })
        }
        (Value::Decimal(d), t) if t.is_integer() => match d.to_i64() {
            Some(n) => check_int(n as i128, t)?,
            None if !d.is_finite() => {
                return Err(DovetailError::sql("0A000", format!("cannot convert {} to {t}", if d.is_nan() { "NaN" } else { "infinity" })));
            }
            None => return Err(out_of_range(t)),
        },
        (Value::Decimal(d), t) if t.is_float() => {
            let n = d.to_f64();
            if (n.is_infinite() && d.is_finite()) || (n == 0.0 && !d.is_zero()) {
                return Err(DovetailError::sql("22003", format!("\"{d}\" is out of range for type double precision")));
            }
            check_float(n, t)?
        }
        (Value::Date(d), Timestamp(_)) => Value::Timestamp(date_to_micros(d)?),
        (Value::Date(d), TimestampTz(_)) => Value::TimestampTz(names.zone().to_utc(date_to_micros(d)?)),
        (Value::TimestampTz(t), Date | Time(_)) => {
            return cast(Value::Timestamp(names.zone().to_local(t)), &Timestamp(None), to, explicit, names);
        }
        (Value::Timestamp(t), Date) => Value::Date(match t {
            INFINITY => i32::MAX,
            NEG_INFINITY => i32::MIN,
            _ => check_date(t.div_euclid(MICROS_PER_DAY))?,
        }),
        (Value::Timestamp(t), Time(_)) => match t {
            INFINITY | NEG_INFINITY => Value::Null,
            _ => Value::Time(t.rem_euclid(MICROS_PER_DAY)),
        },
        (Value::Timestamp(t), TimestampTz(_)) => Value::TimestampTz(names.zone().to_utc(t)),
        (Value::TimestampTz(t), Timestamp(_)) => Value::Timestamp(names.zone().to_local(t)),
        (Value::Time(t), Interval) => Value::Interval(dovetail_common::Interval::new(0, 0, t)),
        (Value::Interval(i), Time(_)) => Value::Time(i.micros.rem_euclid(MICROS_PER_DAY)),
        (Value::Jsonb(b), Json) => Value::Text(crate::text::json(&b, names.dict())),
        (Value::Jsonb(b), t) if !t.is_string() => json_to_scalar(&b, from, t)?,
        (Value::Text(s), t) if t.is_string() => {
            // The blanks at the end of a `char(n)` do not count.
            Value::Text(if matches!(from, Char(_)) { s.trim_end_matches(' ').to_owned() } else { s })
        }
        (Value::Text(s), _) => return parse(&s, to, explicit, names),
        (value, t) if t.is_string() => Value::Text(value_text(&value, from, names)),
        _ => return Err(no_cast(from, to)),
    };
    apply_modifier(converted, to, explicit)
}

/// A value as text, as a cast to `text` gives it.
pub fn value_text(value: &Value, ty: &SqlType, names: &dyn Names) -> String {
    to_text(value, ty, names)
}

fn date_to_micros(days: i32) -> Result<i64> {
    match days {
        i32::MAX => Ok(INFINITY),
        i32::MIN => Ok(NEG_INFINITY),
        _ => (days as i64)
            .checked_mul(MICROS_PER_DAY)
            .ok_or_else(|| DovetailError::sql("22008", "date out of range for timestamp")),
    }
}

fn json_to_scalar(bytes: &[u8], from: &SqlType, to: &SqlType) -> Result<Value> {
    let json = DjbRef::new(bytes)?;
    let error = || DovetailError::sql("22023", format!("cannot cast jsonb {} to type {to}", json.type_name()));
    match (json.tag(), to) {
        (DjbTag::Null, _) => Ok(Value::Null),
        (DjbTag::True, SqlType::Bool) => Ok(Value::Bool(true)),
        (DjbTag::False, SqlType::Bool) => Ok(Value::Bool(false)),
        (DjbTag::Int64, t) if t.is_number() => {
            let n = json.as_i64().unwrap_or(0);
            match t {
                SqlType::Numeric(_) => Ok(Value::Decimal(Decimal::from_i64(n))),
                t if t.is_float() => check_float(n as f64, t),
                t => check_int(n as i128, t),
            }
        }
        (DjbTag::Float64, t) if t.is_float() => check_float(json.as_f64().unwrap_or(0.0), t),
        (DjbTag::Float64, t) if t.is_number() => {
            let d = Decimal::parse_str(&json.number_text().unwrap_or_default())?;
            match t {
                SqlType::Numeric(_) => Ok(Value::Decimal(d)),
                // A half is rounded away from zero, as from `numeric`.
                t => check_int(d.to_i64().ok_or_else(|| out_of_range(t))? as i128, t),
            }
        }
        _ if to.is_number() || *to == SqlType::Bool => Err(error()),
        _ => Err(no_cast(from, to)),
    }
}

/// Reads a text as a value of any type.
pub fn parse(text: &str, ty: &SqlType, explicit: bool, names: &dyn Names) -> Result<Value> {
    let value = match ty {
        SqlType::Jsonb => Value::Jsonb(parse_json_to_djb(text, names.dict())?),
        // `json` keeps its text, so this only checks it.
        SqlType::Json => {
            json_text_kind(text)?;
            Value::Text(text.to_owned())
        }
        SqlType::JsonPath => Value::Text(crate::func::jsonpath::canonical(text)?),
        SqlType::TsVector => Value::Text(crate::fulltext::TsVector::parse(text)?.to_string()),
        SqlType::TsQuery => Value::Text(crate::fulltext::TsQuery::parse(text, None)?.to_string()),
        SqlType::Array(item) => parse_array(text, &|s| parse(s, item, explicit, names))?.into_value(),
        SqlType::Row(_) => return Err(DovetailError::unsupported("input of a value of type record")),
        SqlType::Date | SqlType::Time(_) | SqlType::Timestamp(_) | SqlType::TimestampTz(_) => {
            parse_moment(text, ty, &Local { zone: names.zone(), now: names.now() })?
        }
        SqlType::RegClass | SqlType::RegType | SqlType::RegProc | SqlType::RegNamespace | SqlType::RegRole | SqlType::RegConfig => {
            match text.trim().parse::<u32>() {
                Ok(n) => Value::Int64(n as i64),
                Err(_) => Value::Int64(names.oid_of(ty, text)?),
            }
        }
        _ => parse_plain(text, ty)?,
    };
    apply_modifier(value, ty, explicit)
}

fn parse_moment(text: &str, ty: &SqlType, local: &Local) -> Result<Value> {
    Ok(match ty {
        SqlType::Date => Value::Date(local.date(text)?),
        SqlType::Time(_) => Value::Time(local.time(text)?),
        SqlType::Timestamp(_) => Value::Timestamp(local.timestamp(text)?),
        _ => Value::TimestampTz(local.timestamptz(text)?),
    })
}

/// How a value of the type `"char"` is shown.
pub fn byte_text(byte: u8) -> String {
    match byte {
        0 => String::new(),
        1..=127 => (byte as char).to_string(),
        _ => format!("\\{byte:03o}"),
    }
}

/// The byte of a value of the type `"char"`.
pub fn text_byte(text: &str) -> u8 {
    match text.as_bytes() {
        [b'\\', a @ b'0'..=b'3', b @ b'0'..=b'7', c @ b'0'..=b'7'] => (a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'),
        bytes => bytes.first().copied().unwrap_or(0),
    }
}

/// Reads a text as a value of a type that needs nothing from the database.
pub fn parse_plain(text: &str, ty: &SqlType) -> Result<Value> {
    use SqlType::*;
    Ok(match ty {
        Bool => Value::Bool(parse_bool(text).ok_or_else(|| invalid("boolean", text))?),
        Int2 | Int4 | Int8 | Oid | Xid => Value::Int64(parse_int(text, ty)?),
        InternalChar => Value::Text(byte_text(text_byte(text))),
        Float4 | Float8 => {
            let s = text.trim();
            let word = s.trim_start_matches(['+', '-']).to_ascii_lowercase();
            let special = matches!(word.as_str(), "nan" | "inf" | "infinity");
            let valid = special || word.starts_with(|c: char| c.is_ascii_digit() || c == '.');
            let n = s.parse::<f64>().ok().filter(|_| valid).ok_or_else(|| invalid(ty, text))?;
            let digits = word.split('e').next().unwrap_or("");
            if !special && (n.is_infinite() || (n == 0.0 && digits.contains(|c: char| ('1'..='9').contains(&c)))) {
                return Err(DovetailError::sql("22003", format!("\"{s}\" is out of range for type {ty}")));
            }
            check_float(n, ty)?
        }
        Numeric(_) => {
            Value::Decimal(Decimal::parse_str(text)?)
        }
        Bytea => Value::Blob(parse_bytea(text)?),
        Date | Time(_) | Timestamp(_) | TimestampTz(_) => parse_moment(text, ty, &Local::utc())?,
        SqlType::Interval => Value::Interval(self::Interval::parse(text)?),
        Enum(labels) => Value::Int64(labels.number(text).ok_or_else(|| {
            DovetailError::sql("22P02", format!("invalid input value for enum {ty}: \"{text}\""))
        })?),
        Uuid => Value::Uuid(parse_uuid_str(text)?),
        Array(item) => parse_array(text, &|s| parse_plain(s, item))?.into_value(),
        Vector(item) => {
            let items = text.split_ascii_whitespace().map(|s| parse_plain(s, item)).collect::<Result<Vec<_>>>()?;
            crate::array::Array { dims: vec![(items.len(), 0)], items }.into_value()
        }
        Unknown | Text | Varchar(_) | Char(_) | Name => Value::Text(text.to_owned()),
        _ => return Err(DovetailError::unsupported(format!("input of a value of type {ty}"))),
    })
}

pub fn parse_bool(text: &str) -> Option<bool> {
    let word = text.trim().to_ascii_lowercase();
    match word.as_str() {
        "" | "o" => None,
        "1" | "on" => Some(true),
        "0" | "off" | "of" => Some(false),
        w if "true".starts_with(w) || "yes".starts_with(w) => Some(true),
        w if "false".starts_with(w) || "no".starts_with(w) => Some(false),
        _ => None,
    }
}

fn parse_int(text: &str, ty: &SqlType) -> Result<i64> {
    let s = text.trim();
    let (negative, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let lower = digits.to_ascii_lowercase();
    let (radix, digits) = match lower.get(..2) {
        Some("0x") => (16, &lower[2..]),
        Some("0o") => (8, &lower[2..]),
        Some("0b") => (2, &lower[2..]),
        _ => (10, &lower[..]),
    };
    let misplaced = digits.ends_with('_') || digits.contains("__") || (radix == 10 && digits.starts_with('_'));
    let digits: String = digits.chars().filter(|c| *c != '_').collect();
    if digits.is_empty() || misplaced || !digits.chars().all(|c| c.is_digit(radix)) {
        return Err(invalid(ty, text));
    }
    let error = || DovetailError::sql("22003", format!("value \"{s}\" is out of range for type {ty}"));
    let n = i128::from_str_radix(&digits, radix).map_err(|_| error())?;
    match check_int(if negative { -n } else { n }, ty) {
        Ok(Value::Int64(n)) => Ok(n),
        _ => Err(error()),
    }
}

/// `\x01ff`, or text with `\\` and `\ooo` for bytes.
fn parse_bytea(text: &str) -> Result<Vec<u8>> {
    if let Some(hex) = text.strip_prefix("\\x") {
        let digits: Vec<u8> = hex.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
        if let Some(bad) = digits.iter().find(|b| !b.is_ascii_hexdigit()) {
            return Err(DovetailError::sql("22023", format!("invalid hexadecimal digit: \"{}\"", *bad as char)));
        }
        if digits.len() % 2 != 0 {
            return Err(DovetailError::sql("22023", "invalid hexadecimal data: odd number of digits"));
        }
        let digit = |b: u8| (b as char).to_digit(16).unwrap() as u8;
        return Ok(digits.chunks(2).map(|d| digit(d[0]) << 4 | digit(d[1])).collect());
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
        } else if bytes.get(i + 1) == Some(&b'\\') {
            out.push(b'\\');
            i += 2;
        } else {
            let octal = bytes.get(i + 1..i + 4).filter(|d| (b'0'..=b'3').contains(&d[0]) && d.iter().all(|b| (b'0'..=b'7').contains(b)));
            let octal = octal.ok_or_else(|| invalid("bytea", text))?;
            out.push(octal.iter().fold(0, |n, d| n << 3 | (d - b'0')));
            i += 4;
        }
    }
    Ok(out)
}

/// Reads `{a,"b c",{..}}`.
fn parse_array(text: &str, item: &dyn Fn(&str) -> Result<Value>) -> Result<Array> {
    let malformed = || DovetailError::sql("22P02", format!("malformed array literal: \"{text}\""));
    let mut rest = text.trim();
    let mut lower = vec![];
    if rest.starts_with('[') {
        let (bounds, body) = rest.split_once('=').ok_or_else(malformed)?;
        for bound in bounds.trim().trim_start_matches('[').trim_end_matches(']').split("][") {
            let first = bound.split_once(':').map_or("1", |(low, _)| low);
            lower.push(first.trim().parse::<i32>().map_err(|_| malformed())?);
        }
        rest = body.trim_start();
    }
    let mut chars = rest.char_indices().peekable();
    let array = parse_dimension(&mut chars, item, &malformed, 0)?;
    if chars.any(|(_, c)| !c.is_whitespace()) {
        return Err(malformed());
    }
    let mut array = array;
    for (dim, low) in array.dims.iter_mut().zip(lower) {
        dim.1 = low;
    }
    Ok(array)
}

type Chars<'a> = std::iter::Peekable<std::str::CharIndices<'a>>;

fn parse_dimension(
    chars: &mut Chars<'_>,
    item: &dyn Fn(&str) -> Result<Value>,
    malformed: &dyn Fn() -> DovetailError,
    depth: usize,
) -> Result<Array> {
    fn skip_space(chars: &mut Chars<'_>) -> Option<char> {
        while chars.next_if(|(_, c)| c.is_whitespace()).is_some() {}
        chars.peek().map(|(_, c)| *c)
    }
    if skip_space(chars) != Some('{') || depth >= 6 {
        return Err(malformed());
    }
    chars.next();
    let (mut arrays, mut items) = (vec![], vec![]);
    if skip_space(chars) == Some('}') {
        chars.next();
        return Ok(Array::default());
    }
    loop {
        match skip_space(chars).ok_or_else(malformed)? {
            '{' => arrays.push(parse_dimension(chars, item, malformed, depth + 1)?),
            '"' => {
                chars.next();
                let mut s = String::new();
                loop {
                    match chars.next().ok_or_else(malformed)?.1 {
                        '"' => break,
                        '\\' => s.push(chars.next().ok_or_else(malformed)?.1),
                        c => s.push(c),
                    }
                }
                items.push(item(&s)?);
            }
            _ => {
                let mut s = String::new();
                let mut escaped = false;
                while let Some((_, c)) = chars.next_if(|(_, c)| !matches!(c, ',' | '}' | '{' | '"')) {
                    if c == '\\' {
                        escaped = true;
                        s.push(chars.next().ok_or_else(malformed)?.1);
                    } else {
                        s.push(c);
                    }
                }
                let word = s.trim_end();
                if word.is_empty() {
                    return Err(malformed());
                }
                let null = !escaped && word.eq_ignore_ascii_case("null");
                items.push(if null { Value::Null } else { item(word)? });
            }
        }
        match (skip_space(chars), chars.next()) {
            (Some(','), _) => {}
            (Some('}'), _) => break,
            _ => return Err(malformed()),
        }
    }
    if arrays.is_empty() {
        Ok(Array::from_items(items))
    } else if items.is_empty() {
        Array::nest(arrays).map_err(|_| malformed())
    } else {
        Err(malformed())
    }
}

/// The type that all of `types` can become, as for the branches of a CASE or the columns of a UNION.
pub fn common_type<'a>(types: impl IntoIterator<Item = &'a SqlType>, what: &str) -> Result<SqlType> {
    let mut common: Option<SqlType> = None;
    let mut has_literal = false;
    for ty in types {
        if *ty == SqlType::Unknown {
            has_literal = true;
            continue;
        }
        common = Some(match common {
            None => ty.clone(),
            Some(c) if c == *ty => c,
            Some(c) if c.base() == ty.base() => c.base(),
            Some(c) if category(&c) != category(ty) => {
                return Err(DovetailError::sql("42804", format!("{what} types {c} and {ty} cannot be matched")));
            }
            Some(c) => {
                let forward = cast_kind(&c, ty) == Some(CastKind::Implicit);
                let backward = cast_kind(ty, &c) == Some(CastKind::Implicit);
                match (forward, backward) {
                    // Every text can become any other one, so the first type stays, but `name` only becomes `text`.
                    (true, true) if c.is_string() => if *ty == SqlType::Name && c != SqlType::Text { SqlType::Name } else { c.base() },
                    (true, _) => ty.base(),
                    (_, true) => c.base(),
                    _ => return Err(DovetailError::sql("42804", format!("{what} types {c} and {ty} cannot be matched"))),
                }
            }
        });
    }
    // Lengths and precisions stay only if all values have them.
    Ok(common.map_or(SqlType::Text, |c| if has_literal { c.base() } else { c }))
}

/// Types of one category can be mixed, those of others need a cast.
pub fn category(ty: &SqlType) -> u8 {
    use SqlType::*;
    match ty {
        Bool => b'B',
        t if t.is_number() || t.is_oid() => b'N',
        t if t.is_string() => b'S',
        Date | Time(_) | Timestamp(_) | TimestampTz(_) => b'D',
        SqlType::Interval => b'T',
        Array(_) | Vector(_) => b'A',
        InternalChar | NodeTree => b'Z',
        Unknown => b'X',
        Bytea => b'1',
        Json => b'2',
        Jsonb => b'3',
        Uuid => b'4',
        Enum(_) => b'E',
        _ => b'P',
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Knows no tables.
    #[derive(Default)]
    pub(crate) struct NoNames(pub JsonKeyDict);

    impl Names for NoNames {
        fn dict(&self) -> &JsonKeyDict {
            &self.0
        }
        fn name_of(&self, _: &SqlType, oid: i64) -> String {
            oid.to_string()
        }
        fn oid_of(&self, _: &SqlType, name: &str) -> Result<i64> {
            Err(DovetailError::sql("42P01", format!("relation \"{name}\" does not exist")))
        }
    }

    fn through(text: &str, types: &[SqlType]) -> std::result::Result<String, &'static str> {
        let names = NoNames::default();
        let run = || {
            let mut value = parse(text, &types[0], true, &names)?;
            for pair in types.windows(2) {
                value = cast(value, &pair[0], &pair[1], true, &names)?;
            }
            Ok(value_text(&value, types.last().unwrap(), &names))
        };
        run().map_err(|e| match e {
            DovetailError::Sql { code, .. } => code,
            other => panic!("{other}"),
        })
    }

    #[test]
    fn casts_agree_with_postgresql() {
        use SqlType::*;
        let list = |t| Array(Box::new(t));
        let cases: Vec<(&str, Vec<SqlType>, std::result::Result<&str, &str>)> = vec![
            (" 42 ", vec![Int4], Ok("42")),
            ("0x1F", vec![Int4], Ok("31")),
            ("1_000", vec![Int4], Ok("1000")),
            ("3000000000", vec![Int4], Err("22003")),
            ("3000000000", vec![Int8, Int4], Err("22003")),
            ("1.5", vec![Int4], Err("22P02")),
            ("", vec![Int4], Err("22P02")),
            ("2.5", vec![Numeric(None), Int4], Ok("3")),
            ("2.5", vec![Float8, Int4], Ok("2")),
            ("0.1", vec![Float4, Numeric(None)], Ok("0.1")),
            ("0.1", vec![Float4, Float8], Ok("0.10000000149011612")),
            ("1e400", vec![Float8], Err("22003")),
            ("123.456", vec![Numeric(Some((5, 2)))], Ok("123.46")),
            ("1234.5", vec![Numeric(Some((5, 2)))], Err("22003")),
            ("yes", vec![Bool], Ok("t")),
            ("yes", vec![Bool, Text], Ok("true")),
            ("maybe", vec![Bool], Err("22P02")),
            ("abc", vec![Char(Some(5))], Ok("abc  ")),
            ("abc", vec![Char(Some(5)), Text], Ok("abc")),
            ("abcdef", vec![Varchar(Some(3))], Ok("abc")),
            ("2024-01-31 23:59:59.9999", vec![Timestamp(Some(0))], Ok("2024-02-01 00:00:00")),
            ("2024-01-31 10:00", vec![Timestamp(None), Date], Ok("2024-01-31")),
            ("{1,2,NULL}", vec![list(Int4), list(Text)], Ok("{1,2,NULL}")),
            ("{{1,2},{3,4}}", vec![list(Int4)], Ok("{{1,2},{3,4}}")),
            (r#"{"a b",c,"NULL","\"x\""}"#, vec![list(Text)], Ok(r#"{"a b",c,"NULL","\"x\""}"#)),
            ("[2:3]={1,2}", vec![list(Int4)], Ok("[2:3]={1,2}")),
            ("{1,2", vec![list(Int4)], Err("22P02")),
            ("{{1},{2,3}}", vec![list(Int4)], Err("22P02")),
            ("\\x0aFF", vec![Bytea], Ok("\\x0aff")),
            ("a\\000b", vec![Bytea], Ok("\\x610062")),
            ("5", vec![Jsonb, Int4], Ok("5")),
            ("\"5\"", vec![Jsonb, Int4], Err("22023")),
            ("{bad", vec![Jsonb], Err("22P02")),
        ];
        for (text, types, expected) in cases {
            assert_eq!(through(text, &types), expected.map(str::to_owned), "{text} as {types:?}");
        }
    }

    #[test]
    fn common_types() {
        use SqlType::*;
        let common = |a, b| common_type([&a, &b], "UNION").ok();
        assert_eq!(common(Int4, Numeric(Some((5, 2)))), Some(Numeric(None)));
        assert_eq!(common(Unknown, Int4), Some(Int4));
        assert_eq!(common(Unknown, Numeric(Some((5, 2)))), Some(Numeric(None)));
        assert_eq!(common(Text, Varchar(Some(3))), Some(Text));
        assert_eq!(common(Varchar(Some(3)), Text), Some(Varchar(None)));
        assert_eq!(common(Unknown, Unknown), Some(Text));
        assert_eq!(common(Varchar(Some(3)), Varchar(Some(5))), Some(Varchar(None)));
        assert_eq!(common(Date, Timestamp(None)), Some(Timestamp(None)));
        assert_eq!(common(Int4, Text), None);
        assert_eq!(common(Float4, Int8), Some(Float4));
    }
}
