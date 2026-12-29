//! Functions of `json`, which keeps its text as it was written, and of `jsonb`.

use std::borrow::Cow;
use std::collections::HashSet;

use dovetail_common::datetime::{format_date, format_timestamp_json};
use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_json::{
    self as json, build_array, build_bool, build_null, build_number, build_object, build_string, json_text_kind,
    parse_json_to_djb, push_json_string, DjbRef, DjbTag, JsonKeyDict,
};

use super::jsonpath::Quick;
use super::{jsonpath, Args, Def, SetDef};
use crate::array::Array;
use crate::cast::{parse, value_text, Names};
use crate::eval::Env;
use crate::plan::SearchKind;

fn text(s: impl Into<String>) -> Result<Value> {
    Ok(Value::Text(s.into()))
}

fn invalid(message: impl Into<String>) -> DovetailError {
    DovetailError::sql("22023", message)
}

/// Where the JSON value that starts at `at` ends. The text is valid JSON.
fn value_end(s: &[u8], at: usize) -> usize {
    let (mut i, mut depth, mut in_string) = (at, 0usize, false);
    while i < s.len() {
        match s[i] {
            b'\\' if in_string => i += 1,
            b'"' => {
                in_string = !in_string;
                if !in_string && depth == 0 {
                    return i + 1;
                }
            }
            _ if in_string => {}
            b'{' | b'[' => depth += 1,
            b'}' | b']' if depth == 0 => return i,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            b',' | b':' | b' ' | b'\t' | b'\n' | b'\r' if depth == 0 => return i,
            _ => {}
        }
        i += 1;
    }
    s.len()
}

/// The values directly inside an array or object. For an object, keys and values take turns.
fn raw_parts(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = vec![];
    let mut i = 1;
    while i < bytes.len() {
        match bytes[i] {
            b',' | b':' | b' ' | b'\t' | b'\n' | b'\r' => i += 1,
            b']' | b'}' => break,
            _ => {
                let end = value_end(bytes, i);
                parts.push(&s[i..end]);
                i = end;
            }
        }
    }
    parts
}

fn raw_string(s: &str) -> Result<String> {
    if !s.contains('\\') {
        return Ok(s[1..s.len() - 1].to_owned());
    }
    let value = parse_json_to_djb(s, &JsonKeyDict::new())?;
    Ok(DjbRef::new(&value)?.as_str().unwrap_or_default().to_owned())
}

/// A value of either type.
#[derive(Clone, Copy)]
pub enum Doc<'a> {
    Raw(&'a str),
    Binary(DjbRef<'a>, &'a JsonKeyDict),
}

impl<'a> Doc<'a> {
    fn raw(s: &'a str) -> Doc<'a> {
        Doc::Raw(s.trim_matches([' ', '\t', '\n', '\r']))
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Doc::Binary(d, _) => d.type_name(),
            Doc::Raw(s) => match s.as_bytes().first() {
                Some(b'{') => "object",
                Some(b'[') => "array",
                Some(b'"') => "string",
                Some(b't' | b'f') => "boolean",
                Some(b'n') => "null",
                _ => "number",
            },
        }
    }

    pub fn value(&self) -> Value {
        match self {
            Doc::Raw(s) => Value::Text((*s).to_owned()),
            Doc::Binary(d, _) => Value::Jsonb(d.as_bytes()[..d.encoded_len()].to_vec()),
        }
    }

    /// The content of a string and the JSON text of anything else but null.
    pub fn text(&self) -> Result<Value> {
        Ok(match self {
            Doc::Binary(d, dict) => d.to_pg_text(dict).map_or(Value::Null, Value::Text),
            Doc::Raw(s) => match s.as_bytes().first() {
                Some(b'"') => Value::Text(raw_string(s)?),
                Some(b'n') => Value::Null,
                _ => Value::Text((*s).to_owned()),
            },
        })
    }

    fn json_text(&self) -> String {
        match self {
            Doc::Raw(s) => (*s).to_owned(),
            Doc::Binary(d, dict) => d.to_json_string(dict),
        }
    }

    pub fn items(&self) -> Vec<Doc<'a>> {
        match self {
            Doc::Raw(s) => raw_parts(s).into_iter().map(Doc::Raw).collect(),
            Doc::Binary(d, dict) => d.array_iter().into_iter().flatten().map(|d| Doc::Binary(d, dict)).collect(),
        }
    }

    pub fn fields(&self) -> Result<Vec<(String, Doc<'a>)>> {
        match self {
            Doc::Raw(s) => raw_parts(s).chunks(2).map(|f| Ok((raw_string(f[0])?, Doc::Raw(f[1])))).collect(),
            Doc::Binary(d, dict) => {
                Ok(d.sorted_entries(dict).into_iter().map(|(key, d)| (key, Doc::Binary(d, dict))).collect())
            }
        }
    }

    pub fn field(&self, key: &str) -> Result<Option<Doc<'a>>> {
        match self {
            Doc::Binary(d, dict) => Ok(d.object_get(key, dict).map(|d| Doc::Binary(d, dict))),
            Doc::Raw(s) if s.starts_with('{') => {
                // The last of several fields with one name counts.
                Ok(self.fields()?.into_iter().rev().find(|(name, _)| name == key).map(|(_, d)| d))
            }
            Doc::Raw(_) => Ok(None),
        }
    }

    pub fn item(&self, index: i64) -> Option<Doc<'a>> {
        match self {
            Doc::Binary(d, dict) => d.array_get(index as isize).map(|d| Doc::Binary(d, dict)),
            Doc::Raw(s) if s.starts_with('[') => {
                let parts = raw_parts(s);
                let index = if index < 0 { parts.len() as i64 + index } else { index };
                parts.get(usize::try_from(index).ok()?).map(|s| Doc::Raw(s))
            }
            Doc::Raw(_) => None,
        }
    }

    fn at_path(&self, path: &[String]) -> Result<Option<Doc<'a>>> {
        let mut doc = *self;
        for step in path {
            let next = match doc.kind() {
                "object" => doc.field(step)?,
                "array" => step.trim().parse().ok().and_then(|i| doc.item(i)),
                _ => None,
            };
            match next {
                Some(next) => doc = next,
                None => return Ok(None),
            }
        }
        Ok(Some(doc))
    }

    /// A whole number of a binary document if the type can hold it.
    fn whole_number(&self, ty: &SqlType) -> Option<Value> {
        let Doc::Binary(d, _) = self else { return None };
        let n = d.as_i64()?;
        let fits = match ty {
            SqlType::Int2 => i16::try_from(n).is_ok(),
            SqlType::Int4 => i32::try_from(n).is_ok(),
            SqlType::Int8 => true,
            _ => false,
        };
        fits.then_some(Value::Int64(n))
    }

    /// Converts to a type as `jsonb_to_record` does.
    pub fn convert(&self, ty: &SqlType, names: &dyn Names) -> Result<Value> {
        if let Some(n) = self.whole_number(ty) {
            return Ok(n);
        }
        if self.kind() == "null" {
            return Ok(Value::Null);
        }
        match (ty, self.kind()) {
            (SqlType::Json, _) => Ok(Value::Text(self.json_text())),
            (SqlType::Jsonb, _) => match self {
                Doc::Raw(s) => Ok(Value::Jsonb(parse_json_to_djb(s, names.dict())?)),
                Doc::Binary(..) => Ok(self.value()),
            },
            (SqlType::Array(item), "array") => Ok(self.to_array(item, names)?.into_value()),
            _ => match self.text()? {
                Value::Text(s) => parse(&s, ty, false, names),
                other => Ok(other),
            },
        }
    }

    fn to_array(self, item: &SqlType, names: &dyn Names) -> Result<Array> {
        let docs = self.items();
        if docs.first().is_some_and(|d| d.kind() == "array") && !matches!(item, SqlType::Json | SqlType::Jsonb) {
            return Array::nest(docs.iter().map(|d| d.to_array(item, names)).collect::<Result<_>>()?);
        }
        Ok(Array::from_items(docs.iter().map(|d| d.convert(item, names)).collect::<Result<_>>()?))
    }
}

pub(super) fn doc<'a>(a: &Args<'a>, i: usize) -> Result<Doc<'a>> {
    match a.types[i] {
        SqlType::Json => Ok(Doc::raw(a.text(i)?)),
        _ => Ok(Doc::Binary(a.json(i)?, a.env.dict())),
    }
}

/// Appends a value as JSON text without extra blanks.
pub fn push_json(value: &Value, ty: &SqlType, names: &dyn Names, out: &mut String) {
    match (value, ty) {
        (Value::Null, _) => out.push_str("null"),
        (Value::Bool(b), _) => out.push_str(if *b { "true" } else { "false" }),
        // The JSON text of a row, see `__json_record`.
        (Value::Text(s), SqlType::Json | SqlType::Record | SqlType::Row(_)) => out.push_str(s),
        (Value::Text(s), _) => push_json_string(s, out),
        (Value::Date(d), _) => push_json_string(&format_date(*d), out),
        (Value::Timestamp(t), _) => push_json_string(&format_timestamp_json(*t, None), out),
        (Value::TimestampTz(t), _) => push_json_string(&format_timestamp_json(*t, Some(names.zone())), out),
        (Value::Array(bytes), SqlType::Array(item)) => match Array::read(bytes, item) {
            Ok(array) if !array.dims.is_empty() => {
                push_json_array(&array.dims, &mut array.items.iter(), item, names, out);
            }
            _ => out.push_str("[]"),
        },
        _ => {
            let shown = value_text(value, ty, names);
            let number = ty.is_number() && shown.ends_with(|c: char| c.is_ascii_digit());
            match value {
                Value::Jsonb(_) => out.push_str(&shown),
                _ if number => out.push_str(&shown),
                _ => push_json_string(&shown, out),
            }
        }
    }
}

fn push_json_array(
    dims: &[(usize, i32)],
    items: &mut std::slice::Iter<'_, Value>,
    ty: &SqlType,
    names: &dyn Names,
    out: &mut String,
) {
    out.push('[');
    for i in 0..dims[0].0 {
        if i > 0 {
            out.push(',');
        }
        if dims.len() > 1 {
            push_json_array(&dims[1..], items, ty, names, out);
        } else if let Some(item) = items.next() {
            push_json(item, ty, names, out);
        }
    }
    out.push(']');
}

/// A value as `jsonb`.
pub fn to_jsonb(value: &Value, ty: &SqlType, names: &dyn Names) -> Result<Vec<u8>> {
    Ok(match (value, ty) {
        (Value::Null, _) => build_null(),
        (Value::Bool(b), _) => build_bool(*b),
        (Value::Jsonb(b), _) => b.clone(),
        (Value::Int64(n), t) if t.is_integer() => build_number(&n.to_string())?,
        (Value::Decimal(d), _) if !d.is_finite() => build_string(&d.to_string()),
        (Value::Decimal(d), _) => build_number(&d.to_string())?,
        (Value::Text(s), t) if !matches!(t, SqlType::Json | SqlType::Record | SqlType::Row(_)) => build_string(s),
        _ => {
            let mut out = String::new();
            push_json(value, ty, names, &mut out);
            parse_json_to_djb(&out, names.dict())?
        }
    })
}

/// A value as the key of an object.
pub fn key_text(value: &Value, ty: &SqlType, names: &dyn Names) -> Result<String> {
    if matches!(ty, SqlType::Array(_) | SqlType::Json | SqlType::Jsonb | SqlType::Record | SqlType::Row(_)) {
        return Err(invalid("key value must be scalar, not array, composite, or json"));
    }
    Ok(match value {
        Value::Bool(b) => b.to_string(),
        _ => value_text(value, ty, names),
    })
}

/// Builds a `jsonb` object. Of several values for one key the last one stays.
pub fn object(fields: Vec<(String, Vec<u8>)>, dict: &JsonKeyDict) -> Vec<u8> {
    let entries: Vec<_> = fields.iter().map(|(key, value)| (dict.intern(key), value.as_slice())).collect();
    build_object(entries)
}

fn build_object_args(a: &Args) -> Result<Vec<(String, usize)>> {
    if a.len() % 2 != 0 {
        return Err(invalid("argument list must have even number of elements"));
    }
    let key = |i: usize| match a.is_null(i) {
        true => Err(invalid(format!("argument {}: key must not be null", i + 1))),
        false => Ok((key_text(a.value(i), &a.types[i], a.env)?, i + 1)),
    };
    (0..a.len()).step_by(2).map(key).collect()
}

fn json_build_object(a: &Args, colon: &str, comma: &str) -> Result<Value> {
    let mut out = String::from("{");
    for (n, (key, value)) in build_object_args(a)?.into_iter().enumerate() {
        if n > 0 {
            out.push_str(comma);
        }
        push_json_string(&key, &mut out);
        out.push_str(colon);
        push_json(a.value(value), &a.types[value], a.env, &mut out);
    }
    out.push('}');
    text(out)
}

/// Keys and values of `json_object(text[])` or `json_object(text[], text[])`.
fn object_from_texts(a: &Args) -> Result<Vec<(String, Option<String>)>> {
    let first = a.array(0)?;
    let items: Vec<(Value, Value)> = if a.len() > 1 {
        let second = a.array(1)?;
        if first.dims.len() != second.dims.len() || first.dims.len() > 1 {
            return Err(DovetailError::sql("2202E", "wrong number of array subscripts"));
        }
        if first.items.len() != second.items.len() {
            return Err(DovetailError::sql("2202E", "mismatched array dimensions"));
        }
        first.items.into_iter().zip(second.items).collect()
    } else {
        let valid = match &first.dims[..] {
            [] => true,
            [(len, _)] => len % 2 == 0,
            [_, (len, _)] => *len == 2,
            _ => false,
        };
        if !valid {
            return Err(DovetailError::sql("2202E", "array must have even number of elements"));
        }
        first.items.chunks(2).map(|c| (c[0].clone(), c[1].clone())).collect()
    };
    let pair = |(key, value)| match (key, value) {
        (Value::Text(key), Value::Text(value)) => Ok((key, Some(value))),
        (Value::Text(key), _) => Ok((key, None)),
        _ => Err(DovetailError::sql("22004", "null value not allowed for object key")),
    };
    items.into_iter().map(pair).collect()
}

/// A part of a document as a value of its type or as text.
fn part(found: Option<Doc<'_>>, as_text: bool) -> Result<Value> {
    match found {
        None => Ok(Value::Null),
        Some(d) if as_text => d.text(),
        Some(d) => Ok(d.value()),
    }
}

fn path_part(a: &Args, as_text: bool) -> Result<Value> {
    let array = a.array(1)?;
    if array.items.contains(&Value::Null) {
        return Ok(Value::Null);
    }
    part(doc(a, 0)?.at_path(&a.texts(1)?)?, as_text)
}

fn extract_path(a: &Args, as_text: bool) -> Result<Value> {
    let path = (1..a.len()).map(|i| Ok(a.text(i)?.to_owned())).collect::<Result<Vec<_>>>()?;
    part(doc(a, 0)?.at_path(&path)?, as_text)
}

fn strs(items: &[String]) -> Vec<&str> {
    items.iter().map(String::as_str).collect()
}

/// The keys in an array of one dimension.
fn key_list(a: &Args) -> Result<Vec<String>> {
    if a.array(1)?.dims.len() > 1 {
        return Err(DovetailError::sql("2202E", "wrong number of array subscripts"));
    }
    a.texts(1)
}

/// The steps to a place that is changed. A document without any place there needs no valid ones.
fn steps(a: &Args) -> Result<Vec<String>> {
    key_list(a)?;
    let doc = doc(a, 0)?;
    let is_empty = match doc.kind() {
        "array" => doc.items().is_empty(),
        "object" => doc.fields()?.is_empty(),
        _ => false,
    };
    let items = a.array(1)?.items;
    if is_empty && items.contains(&Value::Null) {
        return Ok(vec![]);
    }
    Ok(items.into_iter().map(|v| if let Value::Text(s) = v { s } else { json::NULL_STEP.into() }).collect())
}

fn delete_keys(a: &Args, keys: &[&str]) -> Result<Value> {
    Ok(Value::Jsonb(json::op_delete_keys(a.json(0)?, keys, a.env.dict())?))
}

fn has_keys(a: &Args, all: bool) -> Result<Value> {
    let (doc, keys) = (a.json(0)?, a.texts(1)?);
    let mut found = keys.iter().map(|k| json::op_key_exists(doc, k, a.env.dict()));
    Ok(Value::Bool(if all { found.all(|x| x) } else { found.any(|x| x) }))
}

fn set(a: &Args, new: DjbRef<'_>, create: bool) -> Result<Value> {
    Ok(Value::Jsonb(json::jsonb_set(a.json(0)?, &strs(&steps(a)?), new, create, a.env.dict())?))
}

const LAX_CHOICES: &str =
    "null_value_treatment must be \"delete_key\", \"return_target\", \"use_json_null\", or \"raise_exception\"";

fn set_lax(a: &Args) -> Result<Value> {
    if a.is_null(0) || a.is_null(1) || (a.len() > 3 && a.is_null(3)) {
        return Ok(Value::Null);
    }
    if a.len() > 4 && a.is_null(4) {
        return Err(invalid(LAX_CHOICES));
    }
    let create = if a.len() > 3 { a.bool(3)? } else { true };
    if !a.is_null(2) {
        return set(a, a.json(2)?, create);
    }
    match if a.len() > 4 { a.text(4)? } else { "use_json_null" } {
        "use_json_null" => set(a, DjbRef::new(&build_null())?, create),
        "delete_key" => {
            Ok(Value::Jsonb(json::op_delete_path(a.json(0)?, &strs(&steps(a)?), a.env.dict())?))
        }
        "return_target" => Ok(a.value(0).clone()),
        "raise_exception" => Err(DovetailError::sql("22004", "JSON value must not be null")),
        _ => Err(invalid(LAX_CHOICES)),
    }
}

fn array_length(a: &Args) -> Result<Value> {
    let doc = doc(a, 0)?;
    match (doc, doc.kind()) {
        (Doc::Binary(d, _), "array") => Ok(Value::Int64(d.array_len().unwrap_or(0) as i64)),
        (_, "array") => Ok(Value::Int64(doc.items().len() as i64)),
        (_, "object") => Err(invalid("cannot get array length of a non-array")),
        _ => Err(invalid("cannot get array length of a scalar")),
    }
}

/// Removes fields that are null from the text, which loses its blanks.
fn strip_raw(doc: Doc<'_>, in_arrays: bool, out: &mut String) -> Result<()> {
    let mut first = true;
    let mut comma = |out: &mut String| {
        if !std::mem::take(&mut first) {
            out.push(',');
        }
    };
    match doc.kind() {
        "object" => {
            out.push('{');
            for (key, value) in doc.fields()? {
                if value.kind() != "null" {
                    comma(out);
                    push_json_string(&key, out);
                    out.push(':');
                    strip_raw(value, in_arrays, out)?;
                }
            }
            out.push('}');
        }
        "array" => {
            out.push('[');
            for item in doc.items() {
                if !in_arrays || item.kind() != "null" {
                    comma(out);
                    strip_raw(item, in_arrays, out)?;
                }
            }
            out.push(']');
        }
        _ => out.push_str(&doc.json_text()),
    }
    Ok(())
}

fn variables<'a>(a: &'a Args<'_>) -> Result<Option<DjbRef<'a>>> {
    if a.len() > 2 { Ok(Some(a.json(2)?)) } else { Ok(None) }
}

fn is_silent(a: &Args) -> Result<bool> {
    if a.len() > 3 { a.bool(3) } else { Ok(false) }
}

/// All values that a path finds. With `silent` an error ends the search.
fn query<'a>(a: &'a Args<'_>, silent: bool) -> Result<Option<Vec<Cow<'a, [u8]>>>> {
    query_in(a, silent, false)
}

/// With `use_zone` times with and without a time zone can be compared and converted.
fn query_in<'a>(a: &'a Args<'_>, silent: bool, use_zone: bool) -> Result<Option<Vec<Cow<'a, [u8]>>>> {
    let path = jsonpath::cached(a.text(1)?)?;
    let clock = jsonpath::SessionClock { zone: a.env.zone(), now: a.env.now(), use_zone };
    let variables = variables(a)?;
    // `silent` does not hide this error.
    if variables.is_some_and(|v| v.tag() != DjbTag::Object) {
        return Err(DovetailError::sql("22023", "\"vars\" argument is not an object"));
    }
    match path.query(a.json(0)?, variables, a.env.dict(), clock) {
        Ok(found) => Ok(Some(found)),
        Err(e) if silent && jsonpath::can_be_silenced(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn path_exists(a: &Args, silent: bool, use_zone: bool) -> Result<Value> {
    Ok(query_in(a, silent, use_zone)?.map_or(Value::Null, |found| Value::Bool(!found.is_empty())))
}

fn path_match(a: &Args, silent: bool, use_zone: bool) -> Result<Value> {
    let Some(found) = query_in(a, silent, use_zone)? else { return Ok(Value::Null) };
    if let [one] = &found[..] {
        match DjbRef::new(one)?.tag() {
            DjbTag::True => return Ok(Value::Bool(true)),
            DjbTag::False => return Ok(Value::Bool(false)),
            DjbTag::Null => return Ok(Value::Null),
            _ => {}
        }
    }
    if silent {
        return Ok(Value::Null);
    }
    Err(DovetailError::sql("22038", "single boolean result is expected"))
}

fn path_array(a: &Args, use_zone: bool) -> Result<Value> {
    let found = query_in(a, is_silent(a)?, use_zone)?.unwrap_or_default();
    Ok(Value::Jsonb(build_array(found.iter().map(|v| &**v))))
}

fn path_first(a: &Args, use_zone: bool) -> Result<Value> {
    let found = query_in(a, is_silent(a)?, use_zone)?.unwrap_or_default();
    Ok(found.into_iter().next().map_or(Value::Null, |v| Value::Jsonb(v.into_owned())))
}

fn path_rows(a: &Args, use_zone: bool, emit: &mut dyn FnMut(Vec<Value>) -> Result<bool>) -> Result<()> {
    for value in query_in(a, is_silent(a)?, use_zone)?.unwrap_or_default() {
        if !emit(vec![Value::Jsonb(value.into_owned())])? {
            break;
        }
    }
    Ok(())
}

/// The first key that an object somewhere in a valid JSON text has twice.
fn repeated_key(s: &str) -> Result<Option<String>> {
    let bytes = s.as_bytes();
    // The keys of the objects around, and nothing for an array.
    let mut around: Vec<Option<HashSet<String>>> = vec![];
    let (mut i, mut is_key) = (0, false);
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                around.push(Some(HashSet::new()));
                is_key = true;
            }
            b'[' => {
                around.push(None);
                is_key = false;
            }
            b'}' | b']' => _ = around.pop(),
            b',' => is_key = matches!(around.last(), Some(Some(_))),
            b':' => is_key = false,
            b'"' => {
                let end = value_end(bytes, i);
                if let (true, Some(Some(keys))) = (is_key, around.last_mut()) {
                    let key = raw_string(&s[i..end])?;
                    if keys.contains(&key) {
                        return Ok(Some(key));
                    }
                    keys.insert(key);
                }
                i = end;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    Ok(None)
}

/// The keys of `JSON_OBJECT` and where their values are.
fn constructed_fields(a: &Args) -> Result<Vec<(String, usize)>> {
    let (strict, unique) = (a.bool(0)?, a.bool(1)?);
    let (mut fields, mut known) = (vec![], HashSet::new());
    for i in (2..a.len()).step_by(2) {
        if a.is_null(i) {
            return Err(DovetailError::sql("22004", "null value not allowed for object key"));
        }
        let key = key_text(a.value(i), &a.types[i], a.env)?;
        if unique && !known.insert(key.clone()) {
            return Err(DovetailError::sql("22030", format!("duplicate JSON object key value: \"{key}\"")));
        }
        if !strict || !a.is_null(i + 1) {
            fields.push((key, i + 1));
        }
    }
    Ok(fields)
}

fn constructed_items(a: &Args) -> Result<Vec<usize>> {
    let strict = a.bool(0)?;
    Ok((1..a.len()).filter(|i| !strict || !a.is_null(*i)).collect())
}

/// What `JSON_QUERY` and the columns of `JSON_TABLE` make of a value.
fn returned(doc: Doc<'_>, omit_quotes: bool, ty: &SqlType, names: &dyn Names) -> Result<Value> {
    if omit_quotes && doc.kind() == "string" {
        return match doc.text()? {
            Value::Text(s) => parse(&s, ty, false, names),
            other => Ok(other),
        };
    }
    match ty {
        SqlType::Bytea => Ok(Value::Blob(doc.json_text().into_bytes())),
        ty if ty.is_string() => parse(&doc.json_text(), ty, false, names),
        SqlType::Json | SqlType::Jsonb if doc.kind() == "null" => parse("null", ty, false, names),
        SqlType::Array(_) if !matches!(doc.kind(), "array" | "null") => {
            Err(DovetailError::sql("22P02", "expected JSON array"))
        }
        SqlType::Int4 if doc.kind() == "boolean" => Ok(Value::Int64((doc.json_text() == "true") as i64)),
        _ => doc.convert(ty, names),
    }
}

/// A JSON text in another type.
pub fn made(json: &str, ty: &SqlType, names: &dyn Names) -> Result<Value> {
    returned(Doc::Raw(json), false, ty, names)
}

/// The value that `JSON_EXISTS`, `JSON_VALUE` or `JSON_QUERY` finds. `None` if there is none.
pub fn search(
    kind: SearchKind, document: &[u8], path: &jsonpath::Path, variables: Option<&[u8]>, ty: &SqlType, env: &Env,
) -> Result<Option<Value>> {
    let clock = jsonpath::SessionClock { zone: env.zone(), now: env.now(), use_zone: true };
    let root = DjbRef::new(document)?;
    let (single, all);
    let found = match path.quick(root, env.dict()) {
        Quick::Nothing => &[][..],
        Quick::Found(one) => {
            single = [Cow::Borrowed(one.as_bytes())];
            &single[..]
        }
        Quick::Unknown => {
            all = path.query(root, variables.map(DjbRef::new).transpose()?, env.dict(), clock)?;
            &all[..]
        }
    };
    let (wraps_many, wraps_one, omit_quotes) = match kind {
        SearchKind::Exists => {
            return Ok(Some(match ty {
                SqlType::Bool => Value::Bool(!found.is_empty()),
                _ => made(if found.is_empty() { "false" } else { "true" }, ty, env)?,
            }));
        }
        SearchKind::Value => (false, false, false),
        SearchKind::Query { wraps_many, wraps_one, omit_quotes } => (wraps_many, wraps_one, omit_quotes),
    };
    let array;
    let one: &[u8] = match found {
        [] => return Ok(None),
        [one] if !wraps_one => one,
        all if wraps_many => {
            array = build_array(all.iter().map(|v| &**v));
            &array
        }
        _ => return Err(DovetailError::sql("22034", "JSON path expression must return single item")),
    };
    let doc = Doc::Binary(DjbRef::new(one)?, env.dict());
    if let Some(n) = doc.whole_number(ty) {
        return Ok(Some(n));
    }
    if kind != SearchKind::Value {
        return returned(doc, omit_quotes, ty, env).map(Some);
    }
    Ok(Some(match (doc.kind(), ty) {
        ("array" | "object", _) => return Err(DovetailError::sql("2203F", "JSON path expression must return single scalar item")),
        ("null", _) => Value::Null,
        (_, SqlType::Json | SqlType::Jsonb) => doc.convert(ty, env)?,
        ("boolean", _) => parse(&doc.json_text()[..1], ty, false, env)?,
        _ => match doc.text()? {
            Value::Text(s) if *ty != SqlType::Text => parse(&s, ty, false, env)?,
            other => other,
        },
    }))
}

/// `document ->> key` as an integer if it is a number that the type can hold.
pub fn whole_field(document: &Value, key: &Value, ty: &SqlType, names: &dyn Names) -> Option<Value> {
    let Value::Jsonb(document) = document else { return None };
    let document = DjbRef::new(document).ok()?;
    let found = match key {
        Value::Text(key) => document.object_get(key, names.dict())?,
        Value::Int64(index) => document.array_get(*index as isize)?,
        _ => return None,
    };
    Doc::Binary(found, names.dict()).whole_number(ty)
}

const BOTH: &str = "json;jsonb";
const PATH_ARGS: &str = "jsonb,jsonpath;jsonb,jsonpath,jsonb;jsonb,jsonpath,jsonb,bool";

pub const FUNCTIONS: &[Def] = &[
    ("->", "json,text;jsonb,text", BOTH, |a| part(doc(a, 0)?.field(a.text(1)?)?, false)),
    ("->", "json,int4;jsonb,int4", BOTH, |a| part(doc(a, 0)?.item(a.int(1)?), false)),
    ("->>", "json,text;jsonb,text", "text", |a| part(doc(a, 0)?.field(a.text(1)?)?, true)),
    ("->>", "json,int4;jsonb,int4", "text", |a| part(doc(a, 0)?.item(a.int(1)?), true)),
    ("#>", "json,text[];jsonb,text[]", BOTH, |a| path_part(a, false)),
    ("#>>", "json,text[];jsonb,text[]", "text", |a| path_part(a, true)),
    ("json_extract_path", "json,variadic text", "json", |a| extract_path(a, false)),
    ("jsonb_extract_path", "jsonb,variadic text", "jsonb", |a| extract_path(a, false)),
    ("json_extract_path_text", "json,variadic text", "text", |a| extract_path(a, true)),
    ("jsonb_extract_path_text", "jsonb,variadic text", "text", |a| extract_path(a, true)),
    ("@>", "jsonb,jsonb", "bool", |a| Ok(Value::Bool(json::op_contains(a.json(0)?, a.json(1)?)))),
    ("<@", "jsonb,jsonb", "bool", |a| Ok(Value::Bool(json::op_contains(a.json(1)?, a.json(0)?)))),
    ("?", "jsonb,text", "bool", |a| Ok(Value::Bool(json::op_key_exists(a.json(0)?, a.text(1)?, a.env.dict())))),
    ("?|", "jsonb,text[]", "bool", |a| has_keys(a, false)),
    ("?&", "jsonb,text[]", "bool", |a| has_keys(a, true)),
    ("||", "jsonb,jsonb", "jsonb", |a| Ok(Value::Jsonb(json::op_concat(a.json(0)?, a.json(1)?)))),
    ("-", "jsonb,text", "jsonb", |a| delete_keys(a, &[a.text(1)?])),
    ("-", "jsonb,text[]", "jsonb", |a| delete_keys(a, &strs(&key_list(a)?))),
    ("-", "jsonb,int4", "jsonb", |a| Ok(Value::Jsonb(json::op_delete_index(a.json(0)?, a.int(1)?)?))),
    ("#-", "jsonb,text[]", "jsonb", |a| {
        Ok(Value::Jsonb(json::op_delete_path(a.json(0)?, &strs(&steps(a)?), a.env.dict())?))
    }),
    ("jsonb_set", "jsonb,text[],jsonb;jsonb,text[],jsonb,bool", "jsonb", |a| {
        set(a, a.json(2)?, if a.len() > 3 { a.bool(3)? } else { true })
    }),
    ("?jsonb_set_lax", "jsonb,text[],jsonb;jsonb,text[],jsonb,bool;jsonb,text[],jsonb,bool,text", "jsonb", set_lax),
    ("jsonb_insert", "jsonb,text[],jsonb;jsonb,text[],jsonb,bool", "jsonb", |a| {
        let after = if a.len() > 3 { a.bool(3)? } else { false };
        let path = steps(a)?;
        Ok(Value::Jsonb(json::jsonb_insert(a.json(0)?, &strs(&path), a.json(2)?, after, a.env.dict())?))
    }),
    ("__is_json", "text,text,bool;json,text,bool;jsonb,text,bool", "bool", |a| {
        let kind = match a.value(0) {
            Value::Jsonb(bytes) => DjbRef::new(bytes)?.type_name(),
            _ => match json_text_kind(a.text(0)?) {
                Ok(kind) => kind,
                Err(_) => return Ok(Value::Bool(false)),
            },
        };
        if a.bool(2)? && a.types[0] != SqlType::Jsonb && repeated_key(a.text(0)?)?.is_some() {
            return Ok(Value::Bool(false));
        }
        Ok(Value::Bool(match a.text(1)? {
            "value" => true,
            "scalar" => kind != "object" && kind != "array",
            wanted => kind == wanted,
        }))
    }),
    ("json_typeof", "json", "text", |a| text(doc(a, 0)?.kind())),
    ("jsonb_typeof", "jsonb", "text", |a| text(doc(a, 0)?.kind())),
    ("json_array_length", "json", "int4", array_length),
    ("jsonb_array_length", "jsonb", "int4", array_length),
    ("json_strip_nulls", "json;json,bool", "json", |a| {
        let mut out = String::new();
        strip_raw(doc(a, 0)?, a.len() > 1 && a.bool(1)?, &mut out)?;
        text(out)
    }),
    ("jsonb_strip_nulls", "jsonb;jsonb,bool", "jsonb", |a| {
        Ok(Value::Jsonb(json::jsonb_strip_nulls(a.json(0)?, a.len() > 1 && a.bool(1)?)))
    }),
    ("jsonb_pretty", "jsonb", "text", |a| text(a.json(0)?.to_json_pretty(a.env.dict()))),
    ("~to_json", "anyelement", "json", |a| {
        let mut out = String::new();
        push_json(a.value(0), &a.types[0], a.env, &mut out);
        text(out)
    }),
    ("~to_jsonb", "anyelement", "jsonb", |a| Ok(Value::Jsonb(to_jsonb(a.value(0), &a.types[0], a.env)?))),
    ("~array_to_json", "anyarray;anyarray,bool", "json", |a| {
        let mut out = String::new();
        push_json(a.value(0), &a.types[0], a.env, &mut out);
        if a.len() > 1 && a.bool(1)? {
            let items: Vec<&str> = raw_parts(&out);
            out = format!("[{}]", items.join(",\n "));
        }
        text(out)
    }),
    // The analyzer turns a whole row in a call of a JSON function into this, with the column names.
    ("?~__json_record", "variadic any", "record", |a| json_build_object(a, ":", ",")),
    ("~row_to_json", "record", "json", |a| text(a.text(0)?)),
    ("?~json_build_object", "variadic any", "json", |a| json_build_object(a, " : ", ", ")),
    ("?~jsonb_build_object", "variadic any", "jsonb", |a| {
        let fields = build_object_args(a)?.into_iter();
        let value = |i: usize| to_jsonb(a.value(i), &a.types[i], a.env);
        let fields = fields.map(|(key, i)| Ok((key, value(i)?))).collect::<Result<_>>()?;
        Ok(Value::Jsonb(object(fields, a.env.dict())))
    }),
    ("?~json_build_array", "variadic any", "json", |a| {
        let mut out = String::from("[");
        for (i, (value, ty)) in a.values.iter().map(|v| &**v).zip(a.types).enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            push_json(value, ty, a.env, &mut out);
        }
        text(out + "]")
    }),
    // The first arguments are flags: if NULL is left out, and if every key may occur only once.
    ("?~__json_object", "bool,bool,variadic any", "json", |a| {
        let mut out = String::from("{");
        for (key, i) in constructed_fields(a)? {
            if out.len() > 1 {
                out.push_str(", ");
            }
            push_json_string(&key, &mut out);
            out.push_str(" : ");
            push_json(a.value(i), &a.types[i], a.env, &mut out);
        }
        text(out + "}")
    }),
    ("?~__jsonb_object", "bool,bool,variadic any", "jsonb", |a| {
        let fields = constructed_fields(a)?.into_iter().map(|(key, i)| Ok((key, to_jsonb(a.value(i), &a.types[i], a.env)?)));
        Ok(Value::Jsonb(object(fields.collect::<Result<_>>()?, a.env.dict())))
    }),
    ("?~__json_array", "bool,variadic any", "json", |a| {
        let mut out = String::from("[");
        for i in constructed_items(a)? {
            if out.len() > 1 {
                out.push_str(", ");
            }
            push_json(a.value(i), &a.types[i], a.env, &mut out);
        }
        text(out + "]")
    }),
    ("?~__jsonb_array", "bool,variadic any", "jsonb", |a| {
        let items = constructed_items(a)?.into_iter().map(|i| to_jsonb(a.value(i), &a.types[i], a.env)).collect::<Result<Vec<_>>>()?;
        Ok(Value::Jsonb(build_array(items.iter().map(Vec::as_slice))))
    }),
    ("__json_unique", "json", "json", |a| match repeated_key(a.text(0)?)? {
        Some(_) => Err(DovetailError::sql("22030", "duplicate JSON object key value")),
        None => Ok(a.value(0).clone()),
    }),
    ("?~jsonb_build_array", "variadic any", "jsonb", |a| {
        let items = a.values.iter().map(|v| &**v).zip(a.types).map(|(v, ty)| to_jsonb(v, ty, a.env)).collect::<Result<Vec<_>>>()?;
        Ok(Value::Jsonb(build_array(items.iter().map(Vec::as_slice))))
    }),
    ("json_object", "text[];text[],text[]", "json", |a| {
        let mut out = String::from("{");
        for (key, value) in object_from_texts(a)? {
            if out.len() > 1 {
                out.push_str(", ");
            }
            push_json_string(&key, &mut out);
            out.push_str(" : ");
            match value {
                Some(value) => push_json_string(&value, &mut out),
                None => out.push_str("null"),
            }
        }
        text(out + "}")
    }),
    ("jsonb_object", "text[];text[],text[]", "jsonb", |a| {
        let value = |v: Option<String>| v.map_or_else(build_null, |s| build_string(&s));
        let fields = object_from_texts(a)?.into_iter().map(|(key, v)| (key, value(v))).collect();
        Ok(Value::Jsonb(object(fields, a.env.dict())))
    }),
    ("@?", "jsonb,jsonpath", "bool", |a| path_exists(a, true, false)),
    ("@@", "jsonb,jsonpath", "bool", |a| path_match(a, true, false)),
    ("jsonb_path_exists", PATH_ARGS, "bool", |a| path_exists(a, is_silent(a)?, false)),
    ("~jsonb_path_exists_tz", PATH_ARGS, "bool", |a| path_exists(a, is_silent(a)?, true)),
    ("jsonb_path_match", PATH_ARGS, "bool", |a| path_match(a, is_silent(a)?, false)),
    ("~jsonb_path_match_tz", PATH_ARGS, "bool", |a| path_match(a, is_silent(a)?, true)),
    ("jsonb_path_query_array", PATH_ARGS, "jsonb", |a| path_array(a, false)),
    ("~jsonb_path_query_array_tz", PATH_ARGS, "jsonb", |a| path_array(a, true)),
    ("jsonb_path_query_first", PATH_ARGS, "jsonb", |a| path_first(a, false)),
    ("~jsonb_path_query_first_tz", PATH_ARGS, "jsonb", |a| path_first(a, true)),
];

type Emit<'e> = &'e mut dyn FnMut(Vec<Value>) -> Result<bool>;

fn elements(a: &Args, as_text: bool, emit: Emit) -> Result<()> {
    let doc = doc(a, 0)?;
    match doc.kind() {
        "array" => {}
        "object" => return Err(invalid("cannot extract elements from an object")),
        _ => return Err(invalid("cannot extract elements from a scalar")),
    }
    let mut give = |item: Doc| emit(vec![if as_text { item.text()? } else { item.value() }]);
    if let Doc::Binary(all, dict) = doc {
        for item in all.array_iter().into_iter().flatten() {
            if !give(Doc::Binary(item, dict))? {
                break;
            }
        }
        return Ok(());
    }
    for item in doc.items() {
        if !give(item)? {
            break;
        }
    }
    Ok(())
}

fn each(a: &Args, as_text: bool, emit: Emit) -> Result<()> {
    let doc = doc(a, 0)?;
    if doc.kind() != "object" {
        return Err(invalid("cannot deconstruct a value that is not an object"));
    }
    for (key, value) in doc.fields()? {
        if !emit(vec![Value::Text(key), if as_text { value.text()? } else { value.value() }])? {
            break;
        }
    }
    Ok(())
}

fn object_keys(a: &Args, emit: Emit) -> Result<()> {
    let doc = doc(a, 0)?;
    if doc.kind() != "object" {
        return Err(invalid(format!("cannot get the keys of a JSON value that is not an object but {}", doc.kind())));
    }
    for (key, _) in doc.fields()? {
        if !emit(vec![Value::Text(key)])? {
            break;
        }
    }
    Ok(())
}

/// The one row of `json_to_record`. NULL gives a row of NULLs.
fn one_record(a: &Args, emit: Emit) -> Result<()> {
    let row = if a.is_null(0) { vec![Value::Null; a.columns.len()] } else { record(a, doc(a, 0)?)? };
    emit(row).map(drop)
}

fn record(a: &Args, doc: Doc<'_>) -> Result<Vec<Value>> {
    if doc.kind() != "object" {
        return Err(invalid("cannot call a function that gives records on a value that is not an object"));
    }
    let cell = |(name, ty): &(String, SqlType)| match doc.field(name)? {
        Some(value) => value.convert(ty, a.env),
        None => Ok(Value::Null),
    };
    a.columns.iter().map(cell).collect()
}

fn records(a: &Args, emit: Emit) -> Result<()> {
    let doc = doc(a, 0)?;
    if doc.kind() != "array" {
        return Err(invalid("cannot call a function that gives a set of records on a value that is not an array"));
    }
    for item in doc.items() {
        if !emit(record(a, item)?)? {
            break;
        }
    }
    Ok(())
}

pub const SETS: &[SetDef] = &[
    // What the path of a `JSON_TABLE` finds. The last argument tells if errors are to be seen.
    ("__json_items", "jsonb,jsonpath,jsonb,bool", "item jsonb", |a, emit| {
        let path = jsonpath::cached(a.text(1)?)?;
        let clock = jsonpath::SessionClock { zone: a.env.zone(), now: a.env.now(), use_zone: true };
        let found = match path.query(a.json(0)?, Some(a.json(2)?), a.env.dict(), clock) {
            Err(e) if !a.bool(3)? && jsonpath::can_be_silenced(&e) => vec![],
            found => found?,
        };
        for item in found {
            if !emit(vec![Value::Jsonb(item.into_owned())])? {
                break;
            }
        }
        Ok(())
    }),
    ("json_array_elements", "json", "value json", |a, emit| elements(a, false, emit)),
    ("jsonb_array_elements", "jsonb", "value jsonb", |a, emit| elements(a, false, emit)),
    ("json_array_elements_text", "json", "value text", |a, emit| elements(a, true, emit)),
    ("jsonb_array_elements_text", "jsonb", "value text", |a, emit| elements(a, true, emit)),
    ("json_each", "json", "key text,value json", |a, emit| each(a, false, emit)),
    ("jsonb_each", "jsonb", "key text,value jsonb", |a, emit| each(a, false, emit)),
    ("json_each_text", "json", "key text,value text", |a, emit| each(a, true, emit)),
    ("jsonb_each_text", "jsonb", "key text,value text", |a, emit| each(a, true, emit)),
    ("json_object_keys", "json", "json_object_keys text", object_keys),
    ("jsonb_object_keys", "jsonb", "jsonb_object_keys text", object_keys),
    // The columns of these come from the query: `AS x(a int, b text)`.
    ("?json_to_record", "json", "", one_record),
    ("?jsonb_to_record", "jsonb", "", one_record),
    ("json_to_recordset", "json", "", records),
    ("jsonb_to_recordset", "jsonb", "", records),
    ("jsonb_path_query", PATH_ARGS, "jsonb_path_query jsonb", |a, emit| path_rows(a, false, emit)),
    ("jsonb_path_query_tz", PATH_ARGS, "jsonb_path_query_tz jsonb", |a, emit| path_rows(a, true, emit)),
];
