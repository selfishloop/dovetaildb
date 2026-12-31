//! Values as text, the way PostgreSQL prints them.

use dovetail_common::datetime::{format_date, format_time, format_timestamp, format_timestamptz};
use dovetail_common::{format_uuid, Result, SqlType, Value};
use dovetail_json::{DjbRef, JsonKeyDict};

use crate::array::Array;
use crate::cast::{Names, Plain};
use crate::func::check_size;

pub fn float8(n: f64) -> String {
    float(n, format!("{n:e}"), 15)
}

pub fn float4(n: f64) -> String {
    float(n, format!("{:e}", n as f32), 6)
}

/// `shortest` is the number as `d.ddde-N` with only the digits needed to read it back.
fn float(n: f64, shortest: String, max_exponent: i32) -> String {
    if n.is_nan() {
        return "NaN".into();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let (digits, exponent) = shortest.split_once('e').unwrap();
    let exponent: i32 = exponent.parse().unwrap();
    if !(-4..max_exponent).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{digits}e{sign}{:02}", exponent.abs());
    }
    let (sign, digits) = match digits.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", digits),
    };
    let digits = digits.replace('.', "");
    if exponent < 0 {
        return format!("{sign}0.{}{digits}", "0".repeat(-exponent as usize - 1));
    }
    let whole = exponent as usize + 1;
    if digits.len() <= whole {
        format!("{sign}{digits}{}", "0".repeat(whole - digits.len()))
    } else {
        format!("{sign}{}.{}", &digits[..whole], &digits[whole..])
    }
}

/// A value as it is sent to clients. NULL gives an empty text; callers check for it before.
/// `names` turns the number of a table, type and so on into its name.
pub fn to_text(value: &Value, ty: &SqlType, names: &dyn Names) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(b) => if *b { "t" } else { "f" }.into(),
        Value::Int64(n) if ty.is_oid() && *ty != SqlType::Oid => names.name_of(ty, *n),
        Value::Int64(n) => match ty {
            SqlType::Enum(ty) => ty.label(*n).map_or_else(|| n.to_string(), str::to_owned),
            _ => n.to_string(),
        },
        Value::Float64(n) if *ty == SqlType::Float4 => float4(*n),
        Value::Float64(n) => float8(*n),
        Value::Decimal(d) => d.to_string(),
        Value::Text(s) => s.clone(),
        Value::Blob(b) => bytea(b),
        Value::Jsonb(b) => json(b, names.dict()),
        Value::Date(d) => format_date(*d),
        Value::Time(t) => format_time(*t),
        Value::Timestamp(t) => format_timestamp(*t),
        Value::TimestampTz(t) => format_timestamptz(*t, names.zone()),
        Value::Interval(i) => i.to_string(),
        Value::Uuid(u) => format_uuid(u),
        Value::Array(b) => {
            let item = ty.item().unwrap_or(&SqlType::Text);
            match Array::read(b, item) {
                Ok(array) if matches!(ty, SqlType::Vector(_)) => {
                    array.items.iter().map(|v| to_text(v, item, names)).collect::<Vec<_>>().join(" ")
                }
                Ok(array) => array_text(&array, &|v| to_text(v, item, names)),
                Err(_) => "{}".into(),
            }
        }
    }
}

/// [`to_text`] with the numbers of tables, types and so on as they are.
pub fn without_names(value: &Value, ty: &SqlType, dict: &JsonKeyDict) -> String {
    to_text(value, ty, &Plain(dict))
}

pub fn bytea(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(2 + bytes.len() * 2);
    out.push_str("\\x");
    push_hex(bytes, &mut out);
    out
}

pub fn push_hex(bytes: &[u8], out: &mut String) {
    for b in bytes {
        out.push(char::from_digit((b >> 4) as u32, 16).unwrap());
        out.push(char::from_digit((b & 15) as u32, 16).unwrap());
    }
}

pub fn json(bytes: &[u8], dict: &JsonKeyDict) -> String {
    match DjbRef::new(bytes) {
        Ok(json) => json.to_json_string(dict),
        Err(_) => "null".into(),
    }
}

/// `{a,"b c",NULL}`, with the bounds in front if one is not 1.
pub fn array_text(array: &Array, item: &dyn Fn(&Value) -> String) -> String {
    let mut out = String::new();
    if array.dims.iter().any(|d| d.1 != 1) {
        for (len, lower) in &array.dims {
            out.push_str(&format!("[{lower}:{}]", *lower as i64 + *len as i64 - 1));
        }
        out.push('=');
    }
    if array.dims.is_empty() {
        return "{}".into();
    }
    let mut items = array.items.iter();
    write_dimension(&array.dims, &mut items, item, &mut out);
    out
}

fn write_dimension(
    dims: &[(usize, i32)],
    items: &mut std::slice::Iter<'_, Value>,
    item: &dyn Fn(&Value) -> String,
    out: &mut String,
) {
    out.push('{');
    for i in 0..dims[0].0 {
        if i > 0 {
            out.push(',');
        }
        if dims.len() > 1 {
            write_dimension(&dims[1..], items, item, out);
            continue;
        }
        match items.next() {
            None | Some(Value::Null) => out.push_str("NULL"),
            Some(value) => push_array_item(&item(value), out),
        }
    }
    out.push('}');
}

fn push_array_item(text: &str, out: &mut String) {
    let special = |c: char| matches!(c, '{' | '}' | ',' | '"' | '\\') || c.is_ascii_whitespace();
    if !text.is_empty() && !text.contains(special) && !text.eq_ignore_ascii_case("null") {
        out.push_str(text);
        return;
    }
    push_quoted(text, out);
}

/// A field of a row such as `(1,"a b",)`, where NULL is empty.
///
/// The quotes of a row in a row double with each level, so there is an end as in PostgreSQL.
pub fn push_record_field(text: &str, out: &mut String) -> Result<()> {
    check_size(out.len() + text.len())?;
    let special = |c: char| matches!(c, '(' | ')' | ',' | '"' | '\\') || c.is_ascii_whitespace();
    if text.is_empty() || text.contains(special) {
        out.push('"');
        for c in text.chars() {
            if matches!(c, '"' | '\\') {
                out.push(c);
            }
            out.push(c);
        }
        out.push('"');
    } else {
        out.push_str(text);
    }
    Ok(())
}

fn push_quoted(text: &str, out: &mut String) {
    out.push('"');
    for c in text.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_have_the_shortest_form() {
        for (n, expected) in [
            (0.0, "0"),
            (-0.0, "-0"),
            (1.0, "1"),
            (0.1 + 0.2, "0.30000000000000004"),
            (1e14, "100000000000000"),
            (1e15, "1e+15"),
            (123456789.125, "123456789.125"),
            (0.0001, "0.0001"),
            (0.00001234, "1.234e-05"),
            (-1.5e300, "-1.5e+300"),
            (f64::NAN, "NaN"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(float8(n), expected);
        }
        assert_eq!(float4(0.1f32 as f64), "0.1");
        assert_eq!(float4(1e6), "1e+06");
        assert_eq!(float4(123456.0), "123456");
    }
}
