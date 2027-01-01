//! Values in the text and binary formats of PostgreSQL. The type of a column or parameter, not the
//! value, decides about the binary format.

use std::borrow::Cow;

use dovetail_common::datetime::{INFINITY, NEG_INFINITY};
use dovetail_common::unicode::Charset;
use dovetail_common::{Decimal, DovetailError, Interval, Result, SqlType, Value};
use dovetail_query::array::Array;
use dovetail_query::cast::{byte_text, parse, parse_plain, text_byte, value_text, Names};

use crate::wire::recode;

/// PostgreSQL counts from 2000-01-01, not from 1970-01-01.
const EPOCH_DAYS: i32 = 10_957;
const EPOCH_MICROS: i64 = EPOCH_DAYS as i64 * 86_400_000_000;

const NUMERIC_NEGATIVE: u16 = 0x4000;
const NUMERIC_NAN: u16 = 0xC000;
const NUMERIC_INFINITY: u16 = 0xD000;
const NUMERIC_NEG_INFINITY: u16 = 0xF000;

fn bad<T>(ty: &SqlType) -> Result<T> {
    Err(DovetailError::sql("22P03", format!("incorrect binary data format for type {ty}")))
}

/// The value ends before it is complete.
fn short() -> DovetailError {
    DovetailError::sql("08P01", "insufficient data left in message")
}

fn append_int(out: &mut Vec<u8>, n: i64) {
    let mut digits = [0u8; 20];
    let (mut at, mut rest) = (digits.len(), n.unsigned_abs());
    loop {
        at -= 1;
        digits[at] = b'0' + (rest % 10) as u8;
        rest /= 10;
        if rest == 0 {
            break;
        }
    }
    if n < 0 {
        out.push(b'-');
    }
    out.extend(&digits[at..]);
}

pub fn write_text(out: &mut Vec<u8>, value: &Value, ty: &SqlType, names: &dyn Names) {
    match value {
        Value::Text(s) => out.extend(s.as_bytes()),
        Value::Int64(n) if ty.is_integer() => append_int(out, *n),
        value => out.extend(value_text(value, ty, names).as_bytes()),
    }
}

/// `value` must not be NULL.
pub fn write_binary(out: &mut Vec<u8>, value: &Value, ty: &SqlType, names: &dyn Names, charset: Option<Charset>) -> Result<()> {
    match value {
        Value::Null => {}
        Value::Bool(b) => out.push(*b as u8),
        Value::Int64(n) => match ty {
            SqlType::Int2 => out.extend((*n as i16).to_be_bytes()),
            SqlType::Int8 => out.extend(n.to_be_bytes()),
            // `integer` and the OIDs, which have no sign
            _ => out.extend((*n as i32).to_be_bytes()),
        },
        Value::Float64(f) if *ty == SqlType::Float4 => out.extend((*f as f32).to_be_bytes()),
        Value::Float64(f) => out.extend(f.to_be_bytes()),
        Value::Decimal(d) => write_numeric(out, d),
        Value::Date(d) if [i32::MAX, i32::MIN].contains(d) => out.extend(d.to_be_bytes()),
        Value::Date(d) => out.extend((d - EPOCH_DAYS).to_be_bytes()),
        Value::Time(t) => out.extend(t.to_be_bytes()),
        Value::Timestamp(t) | Value::TimestampTz(t) if [INFINITY, NEG_INFINITY].contains(t) => out.extend(t.to_be_bytes()),
        Value::Timestamp(t) | Value::TimestampTz(t) => out.extend((t - EPOCH_MICROS).to_be_bytes()),
        Value::Interval(i) => {
            out.extend(i.micros.to_be_bytes());
            out.extend(i.days.to_be_bytes());
            out.extend(i.months.to_be_bytes());
        }
        Value::Uuid(u) => out.extend(u),
        Value::Blob(b) => out.extend(b),
        Value::Text(_) if matches!(ty, SqlType::TsVector | SqlType::TsQuery) => {
            return Err(DovetailError::unsupported(format!("the binary format of {ty}")));
        }
        Value::Text(_) if ty.is_record() => return Err(DovetailError::unsupported("the binary format of rows")),
        Value::Text(s) if *ty == SqlType::InternalChar => out.push(text_byte(s)),
        Value::Text(s) => {
            if *ty == SqlType::JsonPath {
                out.push(1);
            }
            let start = out.len();
            out.extend(s.as_bytes());
            recode(out, start, charset)?;
        }
        Value::Jsonb(_) => {
            // The version of the format
            out.push(1);
            let start = out.len();
            out.extend(value_text(value, ty, names).as_bytes());
            recode(out, start, charset)?;
        }
        Value::Array(bytes) => {
            let item = ty.item().unwrap_or(&SqlType::Text);
            let array = Array::read(bytes, item)?;
            out.extend((array.dims.len() as i32).to_be_bytes());
            out.extend((array.items.contains(&Value::Null) as i32).to_be_bytes());
            out.extend(item.oid().to_be_bytes());
            for (len, lower) in &array.dims {
                out.extend((*len as i32).to_be_bytes());
                out.extend(lower.to_be_bytes());
            }
            for value in &array.items {
                write_sized(out, value, |out| write_binary(out, value, item, names, charset))?;
            }
        }
    }
    Ok(())
}

/// The length of a value and then the value, or the length -1 for NULL.
pub fn write_sized(out: &mut Vec<u8>, value: &Value, write: impl FnOnce(&mut Vec<u8>) -> Result<()>) -> Result<()> {
    let start = out.len();
    out.extend((-1i32).to_be_bytes());
    if *value != Value::Null {
        write(out)?;
        let len = (out.len() - start - 4) as i32;
        out[start..start + 4].copy_from_slice(&len.to_be_bytes());
    }
    Ok(())
}

/// Digits in groups of four, the place of the first group, the sign and the number of digits after the point.
pub fn write_numeric(out: &mut Vec<u8>, d: &Decimal) {
    let mut head = |groups: usize, weight: i16, sign: u16, scale: u16| {
        out.extend((groups as i16).to_be_bytes());
        out.extend(weight.to_be_bytes());
        out.extend(sign.to_be_bytes());
        out.extend(scale.to_be_bytes());
    };
    if !d.is_finite() {
        let infinity = if d.is_negative() { NUMERIC_NEG_INFINITY } else { NUMERIC_INFINITY };
        // For the infinities PostgreSQL sends a number of digits, though they have none.
        return if d.is_nan() { head(0, 0, NUMERIC_NAN, 0) } else { head(0, 0, infinity, 0x20) };
    }
    let (digits, scale) = (d.digits(), d.scale() as usize);
    let whole = digits.len().max(scale) - scale;
    let left = whole.next_multiple_of(4) + scale - digits.len();
    let text = format!("{}{digits}{}", "0".repeat(left), "0".repeat(scale.next_multiple_of(4) - scale));
    let groups: Vec<i16> = text.as_bytes().chunks(4).map(|c| c.iter().fold(0, |n, b| n * 10 + (b - b'0') as i16)).collect();
    let first = groups.iter().position(|g| *g != 0);
    let Some(first) = first else { return head(0, 0, 0, scale as u16) };
    let last = groups.iter().rposition(|g| *g != 0).unwrap_or(first);
    let weight = whole.div_ceil(4) as i16 - 1 - first as i16;
    head(last - first + 1, weight, if d.is_negative() { NUMERIC_NEGATIVE } else { 0 }, scale as u16);
    groups[first..=last].iter().for_each(|g| out.extend(g.to_be_bytes()));
}

fn read_numeric(raw: &[u8]) -> Result<Decimal> {
    let ty = SqlType::Numeric(None);
    let numbers: Vec<[u8; 2]> = raw.chunks_exact(2).map(|c| [c[0], c[1]]).collect();
    let [count, weight, sign, scale, groups @ ..] = &numbers[..] else { return Err(short()) };
    let (weight, sign, scale) = (i16::from_be_bytes(*weight) as i32, u16::from_be_bytes(*sign), u16::from_be_bytes(*scale));
    if u16::from_be_bytes(*count) as usize > groups.len() {
        return Err(short());
    }
    if raw.len() % 2 != 0 || u16::from_be_bytes(*count) as usize != groups.len() || scale > 0x3FFF {
        return bad(&ty);
    }
    match sign {
        NUMERIC_NAN => return Ok(Decimal::NAN),
        NUMERIC_INFINITY => return Ok(Decimal::INFINITY),
        NUMERIC_NEG_INFINITY => return Ok(Decimal::NEG_INFINITY),
        0 | NUMERIC_NEGATIVE => {}
        _ => return bad(&ty),
    }
    let groups: Vec<i16> = groups.iter().map(|g| i16::from_be_bytes(*g)).collect();
    if groups.iter().any(|g| !(0..10_000).contains(g)) {
        return bad(&ty);
    }
    let group = |place: i32| usize::try_from(weight - place).ok().and_then(|i| groups.get(i)).copied().unwrap_or(0);
    let mut text = String::from(if sign == NUMERIC_NEGATIVE { "-0" } else { "0" });
    (0..=weight).rev().for_each(|place| text.push_str(&format!("{:04}", group(place))));
    if scale > 0 {
        text.push('.');
        let start = text.len();
        (1..=scale.div_ceil(4) as i32).for_each(|place| text.push_str(&format!("{:04}", group(-place))));
        text.truncate(start + scale as usize);
    }
    Decimal::parse_str(&text)
}

/// The text that a client has sent.
fn text(raw: &[u8], charset: Option<Charset>) -> Result<Cow<'_, str>> {
    if let Some(charset) = charset.filter(|_| !raw.is_ascii()) {
        return charset.decode(raw).map(Cow::Owned);
    }
    match std::str::from_utf8(raw) {
        Ok(text) if !text.contains('\0') => Ok(Cow::Borrowed(text)),
        _ => Err(DovetailError::sql("22021", "invalid byte sequence for encoding \"UTF8\"")),
    }
}

/// Whether reading a value of the type needs something from the database.
pub fn needs_names(ty: &SqlType, is_binary: bool) -> bool {
    match ty {
        SqlType::Array(_) | SqlType::Vector(_) | SqlType::Json | SqlType::Jsonb | SqlType::JsonPath => true,
        ty => !is_binary && (ty.is_date_time() || ty.is_oid() || matches!(ty, SqlType::Time(_))),
    }
}

/// Reads a parameter. `names` must be there if [`needs_names`] says so.
pub fn read(raw: &[u8], ty: &SqlType, is_binary: bool, names: Option<&dyn Names>, charset: Option<Charset>) -> Result<Value> {
    match (is_binary, names) {
        (true, names) => read_binary(raw, ty, names, charset),
        (false, Some(names)) => parse(&text(raw, charset)?, ty, false, names),
        (false, None) => parse_plain(&text(raw, charset)?, ty),
    }
}

fn read_binary(raw: &[u8], ty: &SqlType, names: Option<&dyn Names>, charset: Option<Charset>) -> Result<Value> {
    fn fixed<const N: usize>(raw: &[u8], ty: &SqlType) -> Result<[u8; N]> {
        match raw.len() < N {
            true => Err(short()),
            false => raw.try_into().or_else(|_| bad(ty)),
        }
    }
    let named = |raw: &[u8]| match names {
        Some(names) => parse(&text(raw, charset)?, ty, false, names),
        None => bad(ty),
    };
    let moment = |raw: &[u8]| match i64::from_be_bytes(fixed(raw, ty)?) {
        t @ (INFINITY | NEG_INFINITY) => Ok(t),
        t => t.checked_add(EPOCH_MICROS).ok_or_else(|| DovetailError::sql("22008", "timestamp out of range")),
    };
    Ok(match ty {
        SqlType::Bool => Value::Bool(fixed::<1>(raw, ty)?[0] != 0),
        SqlType::Int2 => Value::Int64(i16::from_be_bytes(fixed(raw, ty)?) as i64),
        SqlType::Int4 => Value::Int64(i32::from_be_bytes(fixed(raw, ty)?) as i64),
        SqlType::Int8 => Value::Int64(i64::from_be_bytes(fixed(raw, ty)?)),
        ty if ty.is_oid() || *ty == SqlType::Xid => Value::Int64(u32::from_be_bytes(fixed(raw, ty)?) as i64),
        SqlType::Float4 => Value::Float64(f32::from_be_bytes(fixed(raw, ty)?) as f64),
        SqlType::Float8 => Value::Float64(f64::from_be_bytes(fixed(raw, ty)?)),
        SqlType::Numeric(_) => Value::Decimal(read_numeric(raw)?),
        SqlType::Date => match i32::from_be_bytes(fixed(raw, ty)?) {
            d @ (i32::MAX | i32::MIN) => Value::Date(d),
            d => Value::Date(d.checked_add(EPOCH_DAYS).ok_or_else(|| DovetailError::sql("22008", "date out of range"))?),
        },
        SqlType::Time(_) => match i64::from_be_bytes(fixed(raw, ty)?) {
            t @ 0..=86_400_000_000 => Value::Time(t),
            _ => return Err(DovetailError::sql("22008", "time out of range")),
        },
        SqlType::Timestamp(_) => Value::Timestamp(moment(raw)?),
        SqlType::TimestampTz(_) => Value::TimestampTz(moment(raw)?),
        SqlType::Interval => {
            let raw: [u8; 16] = fixed(raw, ty)?;
            let (micros, days, months) = (fixed(&raw[..8], ty)?, fixed(&raw[8..12], ty)?, fixed(&raw[12..], ty)?);
            Value::Interval(Interval { months: i32::from_be_bytes(months), days: i32::from_be_bytes(days), micros: i64::from_be_bytes(micros) })
        }
        SqlType::Uuid => Value::Uuid(fixed(raw, ty)?),
        SqlType::Bytea => Value::Blob(raw.to_vec()),
        SqlType::Enum(_) => parse_plain(&text(raw, charset)?, ty)?,
        SqlType::Json => named(raw)?,
        SqlType::Jsonb | SqlType::JsonPath => match raw {
            [1, raw @ ..] => named(raw)?,
            _ => return bad(ty),
        },
        SqlType::Array(item) | SqlType::Vector(item) => read_array(raw, ty, item, names, charset)?,
        SqlType::InternalChar => Value::Text(byte_text(fixed::<1>(raw, ty)?[0])),
        SqlType::TsVector | SqlType::TsQuery => return Err(DovetailError::unsupported(format!("the binary format of {ty}"))),
        SqlType::Record | SqlType::Row(_) | SqlType::Void => return bad(ty),
        _ => Value::Text(text(raw, charset)?.into_owned()),
    })
}

fn read_array(raw: &[u8], ty: &SqlType, item: &SqlType, names: Option<&dyn Names>, charset: Option<Charset>) -> Result<Value> {
    let mut rest = raw;
    let mut take = |len: usize| match rest.split_at_checked(len) {
        Some((taken, after)) => {
            rest = after;
            Ok(taken)
        }
        None => Err(short()),
    };
    let int = |raw: &[u8]| i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let (dimensions, _, oid) = (int(take(4)?), take(4)?, int(take(4)?));
    if !(0..=6).contains(&dimensions) {
        return bad(ty);
    }
    if oid != item.oid() {
        return Err(DovetailError::sql("42804", format!("binary data has array element type {oid} instead of expected {}", item.oid())));
    }
    let (mut dims, mut count) = (vec![], 1usize);
    for _ in 0..dimensions {
        let (len, lower) = (int(take(4)?), int(take(4)?));
        let len = usize::try_from(len).or_else(|_| bad(ty))?;
        dims.push((len, lower));
        // Every item takes at least 4 bytes.
        count = count.checked_mul(len).filter(|n| *n <= raw.len() / 4).map_or_else(|| bad(ty), Ok)?;
    }
    if dims.is_empty() || count == 0 {
        return Ok(Array::default().into_value());
    }
    let mut items = Vec::with_capacity(count);
    for _ in 0..count {
        items.push(match int(take(4)?) {
            -1 => Value::Null,
            len => read_binary(take(usize::try_from(len).or_else(|_| bad(ty))?)?, item, names, charset)?,
        });
    }
    match take(1) {
        Ok(_) => bad(ty),
        Err(_) => Ok(Array { dims, items }.into_value()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_survive_the_binary_format() {
        let long = format!("{}.{}", "123456789".repeat(20), "00987654321".repeat(9));
        for text in ["0", "0.00", "1", "-1", "10000", "0.0001", "0.00001", "-12345.6789", "100000000", "1234567.10", "NaN", "Infinity", "-Infinity", &long] {
            let mut out = vec![];
            write_numeric(&mut out, &Decimal::parse_str(text).unwrap());
            assert_eq!(read_numeric(&out).unwrap().to_string(), text);
        }
        // What PostgreSQL's numeric_send gives for -12345.6789
        let mut out = vec![];
        write_numeric(&mut out, &Decimal::parse_str("-12345.6789").unwrap());
        assert_eq!(out, [0, 3, 0, 1, 0x40, 0, 0, 4, 0, 1, 0x09, 0x29, 0x1A, 0x85]);
    }

    #[test]
    fn broken_binary_values_are_errors() {
        let array = SqlType::Array(Box::new(SqlType::Int4));
        let huge = [&2i32.to_be_bytes()[..], &0i32.to_be_bytes(), &23i32.to_be_bytes(), &[0x7F, 0xFF, 0xFF, 0xFF, 0, 0, 0, 1].repeat(2)].concat();
        for (ty, raw, code) in [
            (SqlType::Int4, &[1u8, 2][..], "08P01"),
            (SqlType::Int4, &[0; 5], "22P03"),
            (SqlType::Uuid, &[0; 15], "08P01"),
            (SqlType::Numeric(None), &[0, 9, 0, 0, 0, 0, 0, 0], "08P01"),
            (SqlType::Numeric(None), &[0; 10], "22P03"),
            (array.clone(), &huge, "22P03"),
            (array, &[0; 5], "08P01"),
        ] {
            assert_eq!(read(raw, &ty, true, None, None).unwrap_err().sqlstate(), code, "{ty} {raw:?}");
        }
        assert_eq!(read(b"a\0b", &SqlType::Text, false, None, None).unwrap_err().sqlstate(), "22021");
        assert_eq!(read(&[0xFF], &SqlType::Text, true, None, None).unwrap_err().sqlstate(), "22021");
    }
}
