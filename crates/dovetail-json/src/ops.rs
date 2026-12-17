use std::collections::BTreeMap;

use dovetail_common::{DovetailError, Result};

use crate::dict::JsonKeyDict;
use crate::djb::{encode_djb, DjbRef, DjbTag};
use crate::value::JsonValue;

// ============================================================================
// 1. Access Operators: ->, ->>, #>, #>>
// ============================================================================

/// PostgreSQL `doc -> 'key'` (zero-copy!).
#[inline]
pub fn op_arrow_key<'a>(doc: DjbRef<'a>, key: &str, dict: &JsonKeyDict) -> Option<DjbRef<'a>> {
    doc.object_get(key, dict)
}

/// PostgreSQL `doc -> idx` with negative index support (zero-copy!).
#[inline]
pub fn op_arrow_idx<'a>(doc: DjbRef<'a>, idx: isize) -> Option<DjbRef<'a>> {
    doc.array_get(idx)
}

/// PostgreSQL `doc ->> 'key'`.
#[inline]
pub fn op_arrow_text_key(doc: DjbRef<'_>, key: &str, dict: &JsonKeyDict) -> Option<String> {
    doc.object_get(key, dict)?.to_pg_text(dict)
}

/// PostgreSQL `doc ->> idx`.
#[inline]
pub fn op_arrow_text_idx(doc: DjbRef<'_>, idx: isize, dict: &JsonKeyDict) -> Option<String> {
    doc.array_get(idx)?.to_pg_text(dict)
}

/// PostgreSQL `doc #> path` (navigates mixed object keys & array indices, zero-copy!).
pub fn op_hash_arrow<'a>(doc: DjbRef<'a>, path: &[&str], dict: &JsonKeyDict) -> Option<DjbRef<'a>> {
    let mut cur = doc;
    for &seg in path {
        cur = match cur.tag() {
            DjbTag::Object => cur.object_get(seg, dict)?,
            DjbTag::Array => {
                let idx = seg.parse::<isize>().ok()?;
                cur.array_get(idx)?
            }
            _ => return None,
        };
    }
    Some(cur)
}

/// PostgreSQL `doc #>> path`.
pub fn op_hash_arrow_text(doc: DjbRef<'_>, path: &[&str], dict: &JsonKeyDict) -> Option<String> {
    op_hash_arrow(doc, path, dict)?.to_pg_text(dict)
}

// ============================================================================
// 2. Containment & Existence Operators: @>, <@, ?, ?|, ?& (ZERO-COPY!)
// ============================================================================

/// Exact numeric/scalar equality for JSONB semantics (e.g. `1 == 1.0`).
#[inline]
pub fn djb_equals(a: DjbRef<'_>, b: DjbRef<'_>) -> bool {
    match (a.tag(), b.tag()) {
        (DjbTag::Null, DjbTag::Null)
        | (DjbTag::False, DjbTag::False)
        | (DjbTag::True, DjbTag::True) => true,
        (DjbTag::Int64, DjbTag::Int64) => a.as_i64() == b.as_i64(),
        (DjbTag::Float64, DjbTag::Float64) => a.as_f64() == b.as_f64(),
        (DjbTag::Int64, DjbTag::Float64) | (DjbTag::Float64, DjbTag::Int64) => {
            a.as_f64() == b.as_f64()
        }
        (DjbTag::String, DjbTag::String) => a.as_str() == b.as_str(),
        (DjbTag::Array, DjbTag::Array) => {
            if a.array_len() != b.array_len() {
                return false;
            }
            a.array_iter()
                .unwrap()
                .zip(b.array_iter().unwrap())
                .all(|(x, y)| djb_equals(x, y))
        }
        (DjbTag::Object, DjbTag::Object) => {
            if a.object_len() != b.object_len() {
                return false;
            }
            a.object_entries()
                .unwrap()
                .zip(b.object_entries().unwrap())
                .all(|((k1, v1), (k2, v2))| k1 == k2 && djb_equals(v1, v2))
        }
        _ => false,
    }
}

/// PostgreSQL `@>` containment operator executed ZERO-COPY directly on `DJB` binary slices!
///
/// Semantics:
/// - Object `@>` Object: every `(key_id, val)` in `right` exists in `left` (O(log k) KeyId lookup)
///   and `op_contains(left_val, right_val)`.
/// - Array `@>` Array: every element in `right` is contained by at least one element in `left`.
/// - Array `@>` Scalar: at least one element in `left` contains the scalar `right`.
/// - Scalar `@>` Scalar: `djb_equals(left, right)`.
pub fn op_contains(left: DjbRef<'_>, right: DjbRef<'_>) -> bool {
    match (left.tag(), right.tag()) {
        (DjbTag::Object, DjbTag::Object) => {
            for (rkid, rval) in right.object_entries().unwrap() {
                match left.object_get_by_key_id(rkid) {
                    Some(lval) => {
                        if !op_contains(lval, rval) {
                            return false;
                        }
                    }
                    None => return false,
                }
            }
            true
        }
        (DjbTag::Array, DjbTag::Array) => {
            for r_elem in right.array_iter().unwrap() {
                let found = left
                    .array_iter()
                    .unwrap()
                    .any(|l_elem| op_contains(l_elem, r_elem));
                if !found {
                    return false;
                }
            }
            true
        }
        (DjbTag::Array, _) => left
            .array_iter()
            .unwrap()
            .any(|l_elem| op_contains(l_elem, right)),
        _ => djb_equals(left, right),
    }
}

/// PostgreSQL `<@` (left is contained by right).
#[inline]
pub fn op_contained_by(left: DjbRef<'_>, right: DjbRef<'_>) -> bool {
    op_contains(right, left)
}

/// PostgreSQL `?` (key exists as top-level object key OR top-level string element in array).
pub fn op_key_exists(doc: DjbRef<'_>, key: &str, dict: &JsonKeyDict) -> bool {
    match doc.tag() {
        DjbTag::Object => doc.object_get(key, dict).is_some(),
        DjbTag::Array => doc
            .array_iter()
            .unwrap()
            .any(|elem| elem.as_str() == Some(key)),
        _ => false,
    }
}

/// PostgreSQL `?|` (any of the given keys exists).
pub fn op_any_key_exists(doc: DjbRef<'_>, keys: &[&str], dict: &JsonKeyDict) -> bool {
    keys.iter().any(|k| op_key_exists(doc, k, dict))
}

/// PostgreSQL `?&` (all of the given keys exist).
pub fn op_all_keys_exist(doc: DjbRef<'_>, keys: &[&str], dict: &JsonKeyDict) -> bool {
    keys.iter().all(|k| op_key_exists(doc, k, dict))
}

// ============================================================================
// 3. Modification & Merging Operators: ||, -, #-
// ============================================================================

/// PostgreSQL `||` concatenation / shallow object merge.
pub fn op_concat(left: DjbRef<'_>, right: DjbRef<'_>, dict: &JsonKeyDict) -> Vec<u8> {
    let lv = left.to_owned_value(dict);
    let rv = right.to_owned_value(dict);
    let merged = match (lv, rv) {
        (JsonValue::Object(mut lm), JsonValue::Object(rm)) => {
            for (k, v) in rm {
                lm.insert(k, v);
            }
            JsonValue::Object(lm)
        }
        (JsonValue::Array(mut la), JsonValue::Array(ra)) => {
            la.extend(ra);
            JsonValue::Array(la)
        }
        (JsonValue::Array(mut la), other) => {
            la.push(other);
            JsonValue::Array(la)
        }
        (other, JsonValue::Array(mut ra)) => {
            ra.insert(0, other);
            JsonValue::Array(ra)
        }
        (a, b) => JsonValue::Array(vec![a, b]),
    };
    encode_djb(&merged, dict)
}

/// PostgreSQL `doc - 'key'` (removes key from object or matching string elements from array).
pub fn op_delete_key(doc: DjbRef<'_>, key: &str, dict: &JsonKeyDict) -> Vec<u8> {
    let mut val = doc.to_owned_value(dict);
    match &mut val {
        JsonValue::Object(map) => {
            map.remove(key);
        }
        JsonValue::Array(items) => {
            items.retain(|e| !matches!(e, JsonValue::String(s) if s == key));
        }
        _ => {}
    }
    encode_djb(&val, dict)
}

/// PostgreSQL `doc - text[]` (removes multiple keys).
pub fn op_delete_keys(doc: DjbRef<'_>, keys: &[&str], dict: &JsonKeyDict) -> Vec<u8> {
    let mut val = doc.to_owned_value(dict);
    match &mut val {
        JsonValue::Object(map) => {
            for &k in keys {
                map.remove(k);
            }
        }
        JsonValue::Array(items) => {
            items.retain(|e| !matches!(e, JsonValue::String(s) if keys.contains(&s.as_str())));
        }
        _ => {}
    }
    encode_djb(&val, dict)
}

/// PostgreSQL `doc - idx` (removes element at index, supporting negative indexes).
pub fn op_delete_index(doc: DjbRef<'_>, idx: isize, dict: &JsonKeyDict) -> Vec<u8> {
    let mut val = doc.to_owned_value(dict);
    if let JsonValue::Array(items) = &mut val {
        let len = items.len() as isize;
        let real = if idx < 0 { len + idx } else { idx };
        if real >= 0 && real < len {
            items.remove(real as usize);
        }
    }
    encode_djb(&val, dict)
}

/// PostgreSQL `doc #- '{a,b,0}'` (deletes nested field or array element at path).
pub fn op_delete_path(doc: DjbRef<'_>, path: &[&str], dict: &JsonKeyDict) -> Vec<u8> {
    if path.is_empty() {
        return doc.as_bytes().to_vec();
    }
    let mut val = doc.to_owned_value(dict);
    delete_path_rec(&mut val, path);
    encode_djb(&val, dict)
}

fn delete_path_rec(cur: &mut JsonValue, path: &[&str]) {
    if path.is_empty() {
        return;
    }
    if path.len() == 1 {
        let seg = path[0];
        match cur {
            JsonValue::Object(map) => {
                map.remove(seg);
            }
            JsonValue::Array(items) => {
                if let Ok(idx) = seg.parse::<isize>() {
                    let len = items.len() as isize;
                    let real = if idx < 0 { len + idx } else { idx };
                    if real >= 0 && real < len {
                        items.remove(real as usize);
                    }
                }
            }
            _ => {}
        }
        return;
    }
    let seg = path[0];
    match cur {
        JsonValue::Object(map) => {
            if let Some(child) = map.get_mut(seg) {
                delete_path_rec(child, &path[1..]);
            }
        }
        JsonValue::Array(items) => {
            if let Ok(idx) = seg.parse::<isize>() {
                let len = items.len() as isize;
                let real = if idx < 0 { len + idx } else { idx };
                if real >= 0 && real < len {
                    delete_path_rec(&mut items[real as usize], &path[1..]);
                }
            }
        }
        _ => {}
    }
}

// ============================================================================
// 4. PostgreSQL Functions: jsonb_set, jsonb_insert, strip_nulls, each, path_query
// ============================================================================

/// PostgreSQL `jsonb_set(target, path, new_value, create_if_missing)`.
pub fn jsonb_set(
    doc: DjbRef<'_>,
    path: &[&str],
    new_val: DjbRef<'_>,
    create_if_missing: bool,
    dict: &JsonKeyDict,
) -> Vec<u8> {
    if path.is_empty() {
        return new_val.as_bytes().to_vec();
    }
    let mut root = doc.to_owned_value(dict);
    let replacement = new_val.to_owned_value(dict);
    set_path_rec(&mut root, path, replacement, create_if_missing);
    encode_djb(&root, dict)
}

fn set_path_rec(cur: &mut JsonValue, path: &[&str], replacement: JsonValue, create_if_missing: bool) {
    if path.len() == 1 {
        let seg = path[0];
        match cur {
            JsonValue::Object(map) => {
                if map.contains_key(seg) || create_if_missing {
                    map.insert(seg.to_owned(), replacement);
                }
            }
            JsonValue::Array(items) => {
                if let Ok(idx) = seg.parse::<isize>() {
                    let len = items.len() as isize;
                    let real = if idx < 0 { len + idx } else { idx };
                    if real >= 0 && real < len {
                        items[real as usize] = replacement;
                    } else if create_if_missing {
                        if idx < 0 {
                            items.insert(0, replacement);
                        } else {
                            items.push(replacement);
                        }
                    }
                }
            }
            _ => {}
        }
        return;
    }
    let seg = path[0];
    match cur {
        JsonValue::Object(map) => {
            if let Some(child) = map.get_mut(seg) {
                set_path_rec(child, &path[1..], replacement, create_if_missing);
            }
        }
        JsonValue::Array(items) => {
            if let Ok(idx) = seg.parse::<isize>() {
                let len = items.len() as isize;
                let real = if idx < 0 { len + idx } else { idx };
                if real >= 0 && real < len {
                    set_path_rec(&mut items[real as usize], &path[1..], replacement, create_if_missing);
                }
            }
        }
        _ => {}
    }
}

/// PostgreSQL `jsonb_insert(target, path, new_value, insert_after)`.
pub fn jsonb_insert(
    doc: DjbRef<'_>,
    path: &[&str],
    new_val: DjbRef<'_>,
    insert_after: bool,
    dict: &JsonKeyDict,
) -> Vec<u8> {
    if path.is_empty() {
        return doc.as_bytes().to_vec();
    }
    let mut root = doc.to_owned_value(dict);
    let val = new_val.to_owned_value(dict);
    insert_path_rec(&mut root, path, val, insert_after);
    encode_djb(&root, dict)
}

fn insert_path_rec(cur: &mut JsonValue, path: &[&str], val: JsonValue, insert_after: bool) {
    if path.len() == 1 {
        let seg = path[0];
        match cur {
            JsonValue::Object(map) => {
                // PostgreSQL jsonb_insert does NOT overwrite existing object keys
                map.entry(seg.to_owned()).or_insert(val);
            }
            JsonValue::Array(items) => {
                if let Ok(idx) = seg.parse::<isize>() {
                    let len = items.len() as isize;
                    let mut pos = if idx < 0 { len + idx } else { idx };
                    if insert_after {
                        pos += 1;
                    }
                    let clamped = pos.clamp(0, len) as usize;
                    items.insert(clamped, val);
                }
            }
            _ => {}
        }
        return;
    }
    let seg = path[0];
    match cur {
        JsonValue::Object(map) => {
            if let Some(child) = map.get_mut(seg) {
                insert_path_rec(child, &path[1..], val, insert_after);
            }
        }
        JsonValue::Array(items) => {
            if let Ok(idx) = seg.parse::<isize>() {
                let len = items.len() as isize;
                let real = if idx < 0 { len + idx } else { idx };
                if real >= 0 && real < len {
                    insert_path_rec(&mut items[real as usize], &path[1..], val, insert_after);
                }
            }
        }
        _ => {}
    }
}

/// PostgreSQL `jsonb_strip_nulls(doc)` — removes all object fields whose value is `null` recursively.
pub fn jsonb_strip_nulls(doc: DjbRef<'_>, dict: &JsonKeyDict) -> Vec<u8> {
    fn strip(v: JsonValue) -> JsonValue {
        match v {
            JsonValue::Object(map) => {
                let mut out = BTreeMap::new();
                for (k, val) in map {
                    if !matches!(val, JsonValue::Null) {
                        out.insert(k, strip(val));
                    }
                }
                JsonValue::Object(out)
            }
            JsonValue::Array(items) => JsonValue::Array(items.into_iter().map(strip).collect()),
            other => other,
        }
    }
    let cleaned = strip(doc.to_owned_value(dict));
    encode_djb(&cleaned, dict)
}

#[inline]
pub fn jsonb_typeof(doc: DjbRef<'_>) -> &'static str {
    doc.type_name()
}

#[inline]
pub fn jsonb_array_length(doc: DjbRef<'_>) -> Option<usize> {
    doc.array_len()
}

pub fn jsonb_object_keys(doc: DjbRef<'_>, dict: &JsonKeyDict) -> Result<Vec<String>> {
    let entries = doc.object_entries().ok_or_else(|| {
        DovetailError::TypeMismatch {
            expected: "object".into(),
            actual: doc.type_name().into(),
        }
    })?;
    Ok(entries
        .map(|(kid, _)| dict.resolve(kid).unwrap_or_default())
        .collect())
}

pub fn jsonb_pretty(doc: DjbRef<'_>, dict: &JsonKeyDict) -> String {
    doc.to_owned_value(dict).to_json_pretty()
}

/// Set-returning `jsonb_each(doc)` -> `(key, DjbRef)` pairs (zero-copy values!).
pub fn jsonb_each<'a>(doc: DjbRef<'a>, dict: &JsonKeyDict) -> Result<Vec<(String, DjbRef<'a>)>> {
    let entries = doc.object_entries().ok_or_else(|| {
        DovetailError::TypeMismatch {
            expected: "object".into(),
            actual: doc.type_name().into(),
        }
    })?;
    Ok(entries
        .map(|(kid, val)| (dict.resolve(kid).unwrap_or_default(), val))
        .collect())
}

/// Set-returning `jsonb_each_text(doc)` -> `(key, Option<String>)` pairs.
pub fn jsonb_each_text(doc: DjbRef<'_>, dict: &JsonKeyDict) -> Result<Vec<(String, Option<String>)>> {
    let entries = doc.object_entries().ok_or_else(|| {
        DovetailError::TypeMismatch {
            expected: "object".into(),
            actual: doc.type_name().into(),
        }
    })?;
    Ok(entries
        .map(|(kid, val)| (dict.resolve(kid).unwrap_or_default(), val.to_pg_text(dict)))
        .collect())
}

/// Set-returning `jsonb_array_elements(doc)` -> zero-copy `Vec<DjbRef>`.
pub fn jsonb_array_elements<'a>(doc: DjbRef<'a>) -> Result<Vec<DjbRef<'a>>> {
    let iter = doc.array_iter().ok_or_else(|| DovetailError::TypeMismatch {
        expected: "array".into(),
        actual: doc.type_name().into(),
    })?;
    Ok(iter.collect())
}

/// Set-returning `jsonb_array_elements_text(doc)`.
pub fn jsonb_array_elements_text(
    doc: DjbRef<'_>,
    dict: &JsonKeyDict,
) -> Result<Vec<Option<String>>> {
    let iter = doc.array_iter().ok_or_else(|| DovetailError::TypeMismatch {
        expected: "array".into(),
        actual: doc.type_name().into(),
    })?;
    Ok(iter.map(|e| e.to_pg_text(dict)).collect())
}

// ============================================================================
// 5. SQL/JSON Path Engine: jsonb_path_query, @? (exists), @@ (match)
// ============================================================================

#[derive(Debug, Clone)]
enum PathOp {
    Key(String),
    WildcardKey,       // .*
    Index(isize),      // [0], [-1]
    WildcardArray,     // [*]
    RecursiveKey(String), // ..city
    Filter {
        field: Option<String>, // None means `@` itself; Some("price") means `@.price`
        cmp: CmpOp,
        rhs: FilterLiteral,
    },
}

#[derive(Debug, Clone, Copy)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone)]
enum FilterLiteral {
    Num(f64),
    Str(String),
    Bool(bool),
    Null,
}

fn parse_sql_jsonpath(expr: &str) -> Result<Vec<PathOp>> {
    let s = expr.trim();
    let mut s = s.strip_prefix('$').unwrap_or(s).trim();
    let mut ops = Vec::new();

    while !s.is_empty() {
        if let Some(rest) = s.strip_prefix("..") {
            let end = rest
                .find(|c: char| matches!(c, '.' | '[' | '?' | ' '))
                .unwrap_or(rest.len());
            let key = &rest[..end];
            if key.is_empty() {
                return Err(DovetailError::InvalidArgument(
                    "Expected key after '..' in JSONPath".into(),
                ));
            }
            ops.push(PathOp::RecursiveKey(key.to_owned()));
            s = rest[end..].trim_start();
        } else if let Some(rest) = s.strip_prefix(".*") {
            ops.push(PathOp::WildcardKey);
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix('.') {
            let end = rest
                .find(|c: char| matches!(c, '.' | '[' | '?' | ' '))
                .unwrap_or(rest.len());
            let key = &rest[..end];
            if !key.is_empty() {
                ops.push(PathOp::Key(key.to_owned()));
            }
            s = rest[end..].trim_start();
        } else if let Some(rest) = s.strip_prefix('[') {
            let close = rest.find(']').ok_or_else(|| {
                DovetailError::InvalidArgument("Unclosed '[' in JSONPath".into())
            })?;
            let inside = rest[..close].trim();
            if inside == "*" {
                ops.push(PathOp::WildcardArray);
            } else if (inside.starts_with('"') && inside.ends_with('"'))
                || (inside.starts_with('\'') && inside.ends_with('\''))
            {
                ops.push(PathOp::Key(inside[1..inside.len() - 1].to_owned()));
            } else {
                let idx = inside.parse::<isize>().map_err(|_| {
                    DovetailError::InvalidArgument(format!("Invalid JSONPath index '{}'", inside))
                })?;
                ops.push(PathOp::Index(idx));
            }
            s = rest[close + 1..].trim_start();
        } else if let Some(rest) = s.strip_prefix('?') {
            let rest = rest.trim_start();
            let rest = rest.strip_prefix('(').ok_or_else(|| {
                DovetailError::InvalidArgument("Expected '(' after '?' in JSONPath filter".into())
            })?;
            let close = rest.find(')').ok_or_else(|| {
                DovetailError::InvalidArgument("Unclosed '(' in JSONPath filter".into())
            })?;
            let pred = rest[..close].trim();
            ops.push(parse_filter_pred(pred)?);
            s = rest[close + 1..].trim_start();
        } else {
            return Err(DovetailError::InvalidArgument(format!(
                "Unexpected JSONPath syntax near '{}'",
                s
            )));
        }
    }
    Ok(ops)
}

fn parse_filter_pred(pred: &str) -> Result<PathOp> {
    // Supported forms: `@.field > 50`, `@.status == "PAID"`, `@ >= 10`
    let (lhs, cmp, rhs_str) = if let Some((l, r)) = pred.split_once("==") {
        (l.trim(), CmpOp::Eq, r.trim())
    } else if let Some((l, r)) = pred.split_once("!=") {
        (l.trim(), CmpOp::Ne, r.trim())
    } else if let Some((l, r)) = pred.split_once(">=") {
        (l.trim(), CmpOp::Ge, r.trim())
    } else if let Some((l, r)) = pred.split_once("<=") {
        (l.trim(), CmpOp::Le, r.trim())
    } else if let Some((l, r)) = pred.split_once('>') {
        (l.trim(), CmpOp::Gt, r.trim())
    } else if let Some((l, r)) = pred.split_once('<') {
        (l.trim(), CmpOp::Lt, r.trim())
    } else {
        return Err(DovetailError::InvalidArgument(format!(
            "Unsupported JSONPath predicate '{}'",
            pred
        )));
    };

    let field = if lhs == "@" {
        None
    } else if let Some(f) = lhs.strip_prefix("@.") {
        Some(f.trim().to_owned())
    } else {
        return Err(DovetailError::InvalidArgument(format!(
            "JSONPath predicate LHS must start with '@': '{}'",
            lhs
        )));
    };

    let rhs = if (rhs_str.starts_with('"') && rhs_str.ends_with('"'))
        || (rhs_str.starts_with('\'') && rhs_str.ends_with('\''))
    {
        FilterLiteral::Str(rhs_str[1..rhs_str.len() - 1].to_owned())
    } else if rhs_str == "true" {
        FilterLiteral::Bool(true)
    } else if rhs_str == "false" {
        FilterLiteral::Bool(false)
    } else if rhs_str == "null" {
        FilterLiteral::Null
    } else {
        let num = rhs_str.parse::<f64>().map_err(|_| {
            DovetailError::InvalidArgument(format!("Invalid JSONPath literal '{}'", rhs_str))
        })?;
        FilterLiteral::Num(num)
    };

    Ok(PathOp::Filter { field, cmp, rhs })
}

fn eval_filter(item: DjbRef<'_>, field: &Option<String>, cmp: CmpOp, rhs: &FilterLiteral, dict: &JsonKeyDict) -> bool {
    let target = match field {
        None => item,
        Some(f) => match item.object_get(f, dict) {
            Some(v) => v,
            None => return false,
        },
    };
    match rhs {
        FilterLiteral::Num(r) => match target.as_f64() {
            Some(l) => match cmp {
                CmpOp::Eq => l == *r,
                CmpOp::Ne => l != *r,
                CmpOp::Lt => l < *r,
                CmpOp::Le => l <= *r,
                CmpOp::Gt => l > *r,
                CmpOp::Ge => l >= *r,
            },
            None => false,
        },
        FilterLiteral::Str(r) => match target.as_str() {
            Some(l) => match cmp {
                CmpOp::Eq => l == r.as_str(),
                CmpOp::Ne => l != r.as_str(),
                CmpOp::Lt => l < r.as_str(),
                CmpOp::Le => l <= r.as_str(),
                CmpOp::Gt => l > r.as_str(),
                CmpOp::Ge => l >= r.as_str(),
            },
            None => false,
        },
        FilterLiteral::Bool(r) => match target.as_bool() {
            Some(l) => match cmp {
                CmpOp::Eq => l == *r,
                CmpOp::Ne => l != *r,
                _ => false,
            },
            None => false,
        },
        FilterLiteral::Null => match cmp {
            CmpOp::Eq => target.is_null(),
            CmpOp::Ne => !target.is_null(),
            _ => false,
        },
    }
}

fn collect_recursive_key<'a>(
    cur: DjbRef<'a>,
    target_kid: u32,
    out: &mut Vec<DjbRef<'a>>,
) {
    match cur.tag() {
        DjbTag::Object => {
            if let Some(v) = cur.object_get_by_key_id(target_kid) {
                out.push(v);
            }
            for (_, v) in cur.object_entries().unwrap() {
                collect_recursive_key(v, target_kid, out);
            }
        }
        DjbTag::Array => {
            for elem in cur.array_iter().unwrap() {
                collect_recursive_key(elem, target_kid, out);
            }
        }
        _ => {}
    }
}

/// PostgreSQL `jsonb_path_query(doc, path)` returning all matching zero-copy `DjbRef` nodes.
pub fn jsonb_path_query<'a>(
    doc: DjbRef<'a>,
    path_expr: &str,
    dict: &JsonKeyDict,
) -> Result<Vec<DjbRef<'a>>> {
    let ops = parse_sql_jsonpath(path_expr)?;
    let mut current = vec![doc];
    let mut next = Vec::new();

    for op in &ops {
        next.clear();
        match op {
            PathOp::Key(k) => {
                if let Some(kid) = dict.lookup(k) {
                    for node in &current {
                        if let Some(v) = node.object_get_by_key_id(kid) {
                            next.push(v);
                        }
                    }
                }
            }
            PathOp::WildcardKey => {
                for node in &current {
                    if let Some(entries) = node.object_entries() {
                        for (_, v) in entries {
                            next.push(v);
                        }
                    }
                }
            }
            PathOp::Index(idx) => {
                for node in &current {
                    if let Some(v) = node.array_get(*idx) {
                        next.push(v);
                    }
                }
            }
            PathOp::WildcardArray => {
                for node in &current {
                    if let Some(elems) = node.array_iter() {
                        next.extend(elems);
                    }
                }
            }
            PathOp::RecursiveKey(k) => {
                if let Some(kid) = dict.lookup(k) {
                    for node in &current {
                        collect_recursive_key(*node, kid, &mut next);
                    }
                }
            }
            PathOp::Filter { field, cmp, rhs } => {
                for node in &current {
                    if eval_filter(*node, field, *cmp, rhs, dict) {
                        next.push(*node);
                    }
                }
            }
        }
        std::mem::swap(&mut current, &mut next);
        if current.is_empty() {
            break;
        }
    }
    Ok(current)
}

/// PostgreSQL `@?` operator (`jsonb_path_exists`).
pub fn op_path_exists(doc: DjbRef<'_>, path_expr: &str, dict: &JsonKeyDict) -> Result<bool> {
    Ok(!jsonb_path_query(doc, path_expr, dict)?.is_empty())
}

/// PostgreSQL `@@` operator (`jsonb_path_match`: returns true if predicate/path evaluates to true or non-empty match).
pub fn op_path_match(doc: DjbRef<'_>, path_expr: &str, dict: &JsonKeyDict) -> Result<bool> {
    let matches = jsonb_path_query(doc, path_expr, dict)?;
    if matches.is_empty() {
        return Ok(false);
    }
    // If single boolean result, return its value; otherwise non-empty filter match returns true
    if matches.len() == 1 {
        if let Some(b) = matches[0].as_bool() {
            return Ok(b);
        }
    }
    Ok(true)
}
