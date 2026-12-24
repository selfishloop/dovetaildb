//! The operators and functions on `jsonb`. Parts that do not change are copied as they are.

use dovetail_common::{DovetailError, Result};

use crate::dict::JsonKeyDict;
use crate::djb::{build_array, build_object, DjbRef, DjbTag};

/// The item of an array that a step of a path names.
fn item_index(step: &str, len: usize) -> Result<isize> {
    let index = step.trim().parse::<i32>().map_err(|_| {
        DovetailError::sql("22P02", format!("path element is not an integer: \"{step}\""))
    })?;
    Ok(if index < 0 { len as isize + index as isize } else { index as isize })
}

/// `doc #> path`
pub fn get_path<'a>(doc: DjbRef<'a>, path: &[&str], dict: &JsonKeyDict) -> Option<DjbRef<'a>> {
    let mut value = doc;
    for step in path {
        value = match value.tag() {
            DjbTag::Object => value.object_get(step, dict)?,
            DjbTag::Array => value.array_get(step.trim().parse::<i32>().ok()? as isize)?,
            _ => return None,
        };
    }
    Some(value)
}

/// `a = b`
pub fn djb_equals(a: DjbRef<'_>, b: DjbRef<'_>) -> bool {
    match (a.tag(), b.tag()) {
        (DjbTag::Int64, DjbTag::Int64) => a.as_i64() == b.as_i64(),
        (DjbTag::Int64 | DjbTag::Float64, DjbTag::Int64 | DjbTag::Float64) => {
            // Only zeros at the end of the fraction may differ.
            let digits = |v: DjbRef<'_>| {
                let text = v.number_text().unwrap_or_default();
                match text.contains('.') {
                    true => text.trim_end_matches('0').trim_end_matches('.').to_owned(),
                    false => text,
                }
            };
            digits(a) == digits(b)
        }
        (DjbTag::String, DjbTag::String) => a.as_str() == b.as_str(),
        (DjbTag::Array, DjbTag::Array) => {
            let mut items = a.array_iter().unwrap().zip(b.array_iter().unwrap());
            a.array_len() == b.array_len() && items.all(|(x, y)| djb_equals(x, y))
        }
        (DjbTag::Object, DjbTag::Object) => {
            let mut entries = a.object_entries().unwrap().zip(b.object_entries().unwrap());
            a.object_len() == b.object_len() && entries.all(|((k, x), (l, y))| k == l && djb_equals(x, y))
        }
        (x, y) => x == y,
    }
}

/// `left @> right`
pub fn op_contains(left: DjbRef<'_>, right: DjbRef<'_>) -> bool {
    match (left.tag(), right.tag()) {
        // Only at the top a single value counts like an array of one item.
        (DjbTag::Array, tag) if !matches!(tag, DjbTag::Array | DjbTag::Object) => {
            left.array_iter().unwrap().any(|item| djb_equals(item, right))
        }
        _ => contains(left, right),
    }
}

fn contains(left: DjbRef<'_>, right: DjbRef<'_>) -> bool {
    match (left.tag(), right.tag()) {
        (DjbTag::Object, DjbTag::Object) => right
            .object_entries()
            .unwrap()
            .all(|(key, value)| left.object_get_by_key_id(key).is_some_and(|l| contains(l, value))),
        (DjbTag::Array, DjbTag::Array) => right
            .array_iter()
            .unwrap()
            .all(|value| left.array_iter().unwrap().any(|item| contains(item, value))),
        _ => djb_equals(left, right),
    }
}

/// `doc ? key`
pub fn op_key_exists(doc: DjbRef<'_>, key: &str, dict: &JsonKeyDict) -> bool {
    match doc.tag() {
        DjbTag::Object => doc.object_get(key, dict).is_some(),
        DjbTag::Array => doc.array_iter().unwrap().any(|item| item.as_str() == Some(key)),
        _ => doc.as_str() == Some(key),
    }
}

/// `left || right`
pub fn op_concat(left: DjbRef<'_>, right: DjbRef<'_>) -> Vec<u8> {
    if let (Some(a), Some(b)) = (left.object_entries(), right.object_entries()) {
        return build_object(a.chain(b).map(|(key, value)| (key, value.as_bytes())));
    }
    let items = |v: DjbRef<'_>| match v.array_iter() {
        Some(items) => items.map(|item| item.as_bytes().to_vec()).collect(),
        None => vec![v.as_bytes().to_vec()],
    };
    let all: Vec<Vec<u8>> = items(left).into_iter().chain(items(right)).collect();
    build_array(all.iter().map(Vec::as_slice))
}

fn scalar_error(what: &str) -> DovetailError {
    DovetailError::sql("22023", format!("cannot {what} scalar"))
}

/// `doc - keys`
pub fn op_delete_keys(doc: DjbRef<'_>, keys: &[&str], dict: &JsonKeyDict) -> Result<Vec<u8>> {
    if let Some(items) = doc.array_iter() {
        let kept = items.filter(|item| item.as_str().is_none_or(|s| !keys.contains(&s)));
        return Ok(build_array(kept.map(|item| item.as_bytes())));
    }
    let ids: Vec<_> = keys.iter().filter_map(|key| dict.lookup(key)).collect();
    let entries = doc.object_entries().ok_or_else(|| scalar_error("delete from"))?;
    Ok(build_object(entries.filter(|(key, _)| !ids.contains(key)).map(|(key, value)| (key, value.as_bytes()))))
}

/// `doc - index`
pub fn op_delete_index(doc: DjbRef<'_>, index: i64) -> Result<Vec<u8>> {
    let len = match doc.tag() {
        DjbTag::Array => doc.array_len().unwrap() as i64,
        DjbTag::Object => {
            return Err(DovetailError::sql("22023", "cannot delete from object using integer index"));
        }
        _ => return Err(scalar_error("delete from")),
    };
    let index = if index < 0 { len + index } else { index };
    let items = doc.array_iter().unwrap().enumerate().filter(|(i, _)| *i as i64 != index);
    Ok(build_array(items.map(|(_, item)| item.as_bytes())))
}

#[derive(Clone, Copy, PartialEq)]
enum Edit {
    Delete,
    /// Creates what is missing if true.
    Set(bool),
    /// After the item instead of before it if true.
    Insert(bool),
}

/// A step of a path that is NULL, which is an error where the path gets to it. No text has a zero character.
pub const NULL_STEP: &str = "\0";

/// `doc #- path`
pub fn op_delete_path(doc: DjbRef<'_>, path: &[&str], dict: &JsonKeyDict) -> Result<Vec<u8>> {
    edit(doc, path, &[], Edit::Delete, dict)
}

pub fn jsonb_set(doc: DjbRef<'_>, path: &[&str], new: DjbRef<'_>, create: bool, dict: &JsonKeyDict) -> Result<Vec<u8>> {
    edit(doc, path, new.as_bytes(), Edit::Set(create), dict)
}

pub fn jsonb_insert(doc: DjbRef<'_>, path: &[&str], new: DjbRef<'_>, after: bool, dict: &JsonKeyDict) -> Result<Vec<u8>> {
    edit(doc, path, new.as_bytes(), Edit::Insert(after), dict)
}

fn edit(doc: DjbRef<'_>, path: &[&str], new: &[u8], how: Edit, dict: &JsonKeyDict) -> Result<Vec<u8>> {
    if !matches!(doc.tag(), DjbTag::Array | DjbTag::Object) {
        return Err(scalar_error(if how == Edit::Delete { "delete path in" } else { "set path in" }));
    }
    edit_step(doc, path, new, how, dict)
}

fn edit_step(doc: DjbRef<'_>, path: &[&str], new: &[u8], how: Edit, dict: &JsonKeyDict) -> Result<Vec<u8>> {
    let unchanged = || Ok(doc.as_bytes().to_vec());
    let Some((step, rest)) = path.split_first() else { return unchanged() };
    if *step == NULL_STEP {
        return Err(DovetailError::sql("22004", "path element is null"));
    }
    let last = rest.is_empty();
    match doc.tag() {
        DjbTag::Object => {
            let old = doc.object_get(step, dict);
            let value = match (old, last, how) {
                (Some(old), false, _) => Some(edit_step(old, rest, new, how, dict)?),
                (Some(_), true, Edit::Delete) => None,
                (Some(_), true, Edit::Set(_)) | (None, true, Edit::Set(true) | Edit::Insert(_)) => Some(new.to_vec()),
                (Some(_), true, Edit::Insert(_)) => {
                    return Err(DovetailError::sql("22023", "cannot replace existing key"));
                }
                _ => return unchanged(),
            };
            let key = dict.intern(step);
            let entries = doc.object_entries().unwrap().filter(|(k, _)| *k != key);
            let entries = entries.map(|(k, v)| (k, v.as_bytes()));
            Ok(build_object(entries.chain(value.iter().map(|v| (key, v.as_slice())))))
        }
        DjbTag::Array => {
            let mut items: Vec<Vec<u8>> = doc.array_iter().unwrap().map(|item| item.as_bytes().to_vec()).collect();
            let index = item_index(step, items.len())?;
            let inside = (0..items.len() as isize).contains(&index);
            match (last, how) {
                (false, _) if inside => {
                    let item = doc.array_get(index).unwrap();
                    items[index as usize] = edit_step(item, rest, new, how, dict)?;
                }
                (true, Edit::Delete) if inside => {
                    items.remove(index as usize);
                }
                (true, Edit::Set(_)) if inside => items[index as usize] = new.to_vec(),
                (true, Edit::Set(true) | Edit::Insert(_)) => {
                    let after = inside && how == Edit::Insert(true);
                    let at = (index + after as isize).clamp(0, items.len() as isize);
                    items.insert(at as usize, new.to_vec());
                }
                _ => return unchanged(),
            }
            Ok(build_array(items.iter().map(Vec::as_slice)))
        }
        _ => unchanged(),
    }
}

/// Removes the members of objects that are null.
pub fn jsonb_strip_nulls(doc: DjbRef<'_>, in_arrays: bool) -> Vec<u8> {
    if let Some(items) = doc.array_iter() {
        let kept = items.filter(|item| !in_arrays || !item.is_null());
        let items: Vec<_> = kept.map(|item| jsonb_strip_nulls(item, in_arrays)).collect();
        return build_array(items.iter().map(Vec::as_slice));
    }
    let Some(entries) = doc.object_entries() else { return doc.as_bytes().to_vec() };
    let entries = entries.filter(|(_, v)| !v.is_null());
    let entries: Vec<_> = entries.map(|(k, v)| (k, jsonb_strip_nulls(v, in_arrays))).collect();
    build_object(entries.iter().map(|(k, v)| (*k, v.as_slice())))
}
