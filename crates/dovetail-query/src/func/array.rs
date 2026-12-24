use dovetail_common::{DovetailError, Result, Value};

use super::string::check_size;
use super::{Args, Def, SetDef};
use crate::array::Array;
use crate::value::{compare, compare_nullable, push_key};

fn int(n: usize) -> Result<Value> {
    Ok(Value::Int64(n as i64))
}

/// Arrays as sets of keys, which contain no NULL.
fn keys(array: &Array) -> std::collections::HashSet<Vec<u8>> {
    let key = |v: &Value| {
        let mut key = vec![];
        push_key(v, &mut key);
        key
    };
    array.items.iter().filter(|v| **v != Value::Null).map(key).collect()
}

/// If every item of `b` is in `a`, which a NULL never is.
fn contains(a: &Array, b: &Array) -> Result<Value> {
    if b.items.contains(&Value::Null) {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(keys(b).is_subset(&keys(a))))
}

fn concat(a: Array, b: Array) -> Result<Array> {
    if a.dims.is_empty() {
        return Ok(b);
    }
    if b.dims.is_empty() {
        return Ok(a);
    }
    let error = || DovetailError::sql("2202E", "cannot concatenate incompatible arrays");
    let mut dims;
    if a.dims.len() == b.dims.len() {
        if a.dims[1..] != b.dims[1..] {
            return Err(error());
        }
        dims = a.dims.clone();
        dims[0].0 += b.dims[0].0;
    } else if a.dims.len() == b.dims.len() + 1 && a.dims[1..].iter().map(|d| d.0).eq(b.dims.iter().map(|d| d.0)) {
        dims = a.dims.clone();
        dims[0].0 += 1;
    } else if b.dims.len() == a.dims.len() + 1 && b.dims[1..].iter().map(|d| d.0).eq(a.dims.iter().map(|d| d.0)) {
        dims = b.dims.clone();
        dims[0].0 += 1;
    } else {
        return Err(error());
    }
    let mut items = a.items;
    items.extend(b.items);
    Ok(Array { dims, items })
}

fn one_dimension(array: &Array) -> Result<()> {
    if array.dims.len() > 1 {
        return Err(DovetailError::sql("22000", "argument must be empty or one-dimensional array"));
    }
    Ok(())
}

/// NULL in place of an array counts as an empty one.
fn or_empty(a: &Args, i: usize) -> Result<Array> {
    if a.is_null(i) { Ok(Array::default()) } else { a.array(i) }
}

fn append(a: &Args, array: usize, item: usize) -> Result<Value> {
    let (mut target, value) = (or_empty(a, array)?, a.value(item).clone());
    one_dimension(&target)?;
    if target.dims.is_empty() {
        return Ok(Array::from_items(vec![value]).into_value());
    }
    target.items.insert(if item > array { target.items.len() } else { 0 }, value);
    target.dims[0].0 += 1;
    Ok(target.into_value())
}

fn cat(a: &Args) -> Result<Value> {
    match (a.is_null(0), a.is_null(1)) {
        (true, _) => Ok(a.value(1).clone()),
        (_, true) => Ok(a.value(0).clone()),
        _ => Ok(concat(a.array(0)?, a.array(1)?)?.into_value()),
    }
}

fn dimension(a: &Args) -> Result<Option<(usize, i32)>> {
    let n = a.int(1)?;
    Ok(a.array(0)?.dims.get((n - 1).max(-1) as usize).copied().filter(|_| n > 0))
}

fn positions(a: &Args) -> Result<impl Iterator<Item = i64>> {
    let array = or_empty(a, 0)?;
    if array.dims.len() > 1 {
        return Err(DovetailError::sql("0A000", "searching for elements in multidimensional arrays is not supported"));
    }
    let wanted = a.value(1).clone();
    let lower = array.dims.first().map_or(1, |d| d.1) as i64;
    let items = array.items.into_iter().enumerate();
    Ok(items.filter(move |(_, v)| compare_nullable(v, &wanted).is_eq()).map(move |(i, _)| i as i64 + lower))
}

fn fill(a: &Args) -> Result<Value> {
    if a.is_null(1) || (a.len() > 2 && a.is_null(2)) {
        return Err(DovetailError::sql("22004", "dimension array or low bound array cannot be null"));
    }
    let lengths = a.array(1)?.items;
    let lowers = if a.len() > 2 { a.array(2)?.items } else { vec![Value::Int64(1); lengths.len()] };
    if lengths.len() != lowers.len() {
        return Err(DovetailError::sql("2202E", "wrong number of array subscripts"));
    }
    let mut dims = vec![];
    let mut count = 1usize;
    for pair in lengths.into_iter().zip(lowers) {
        let (Value::Int64(len), Value::Int64(lower)) = pair else {
            return Err(DovetailError::sql("22004", "dimension values cannot be null"));
        };
        count = count.saturating_mul(usize::try_from(len).unwrap_or(0));
        dims.push((len.max(0) as usize, lower as i32));
    }
    check_size(count.saturating_mul(8))?;
    if count == 0 || dims.is_empty() {
        return Ok(Array::default().into_value());
    }
    Ok(Array { dims, items: vec![a.value(0).clone(); count] }.into_value())
}

fn to_string(a: &Args) -> Result<Value> {
    if a.is_null(0) || a.is_null(1) {
        return Ok(Value::Null);
    }
    let null = if a.len() > 2 && !a.is_null(2) { Some(a.text(2)?) } else { None };
    let (array, ty) = (a.array(0)?, a.item_type(0));
    let mut parts = vec![];
    for item in &array.items {
        match (item, null) {
            (Value::Null, None) => {}
            (Value::Null, Some(null)) => parts.push(null.to_owned()),
            (item, _) => parts.push(crate::cast::value_text(item, ty, a.env)),
        }
    }
    Ok(Value::Text(parts.join(a.text(1)?)))
}

/// Keeps some of the items along the first dimension.
fn keep_rows(mut array: Array, rows: std::ops::Range<usize>) -> Array {
    if rows.is_empty() || array.dims.is_empty() {
        return Array::default();
    }
    let size = array.items.len() / array.dims[0].0;
    array.items = array.items[rows.start * size..rows.end * size].to_vec();
    array.dims[0] = (rows.len(), 1);
    array
}

/// The labels of an enumeration from one to another, where NULL is no limit.
fn enum_range(a: &Args) -> Result<Value> {
    let Some(ty) = a.types[0].enumeration() else { return Err(a.wrong(0)) };
    let limit = |i: usize, none: i64| match a.is_null(i) {
        true => Ok(none),
        false => a.int(i),
    };
    let limits = if a.len() < 2 { i64::MIN..=i64::MAX } else { limit(0, i64::MIN)?..=limit(1, i64::MAX)? };
    let labels = ty.labels.iter().filter(|l| limits.contains(&l.0)).map(|l| Value::Int64(l.0));
    Ok(Array::from_items(labels.collect()).into_value())
}

fn end_label(a: &Args, last: bool) -> Result<Value> {
    let Some(ty) = a.types[0].enumeration() else { return Err(a.wrong(0)) };
    let label = if last { ty.labels.last() } else { ty.labels.first() };
    label.map(|l| Value::Int64(l.0)).ok_or_else(|| DovetailError::sql("55000", format!("enum {} contains no values", a.types[0])))
}

pub const FUNCTIONS: &[Def] = &[
    ("?~enum_first", "anyenum", "anyenum", |a| end_label(a, false)),
    ("?~enum_last", "anyenum", "anyenum", |a| end_label(a, true)),
    ("?~enum_range", "anyenum;anyenum,anyenum", "anyarray", enum_range),
    ("? ||", "anyarray,anyarray", "anyarray", cat),
    ("? ||", "anyarray,anyelement", "anyarray", |a| append(a, 0, 1)),
    ("? ||", "anyelement,anyarray", "anyarray", |a| append(a, 1, 0)),
    ("?array_cat", "anyarray,anyarray", "anyarray", cat),
    ("?array_append", "anyarray,anyelement", "anyarray", |a| append(a, 0, 1)),
    ("?array_prepend", "anyelement,anyarray", "anyarray", |a| append(a, 1, 0)),
    ("@>", "anyarray,anyarray", "bool", |a| contains(&a.array(0)?, &a.array(1)?)),
    ("<@", "anyarray,anyarray", "bool", |a| contains(&a.array(1)?, &a.array(0)?)),
    ("&&", "anyarray,anyarray", "bool", |a| Ok(Value::Bool(!keys(&a.array(0)?).is_disjoint(&keys(&a.array(1)?))))),
    ("array_length", "anyarray,int4", "int4", |a| dimension(a)?.map_or(Ok(Value::Null), |d| int(d.0))),
    ("array_lower", "anyarray,int4", "int4", |a| Ok(dimension(a)?.map_or(Value::Null, |d| Value::Int64(d.1 as i64)))),
    ("array_upper", "anyarray,int4", "int4", |a| {
        Ok(dimension(a)?.map_or(Value::Null, |d| Value::Int64(d.1 as i64 + d.0 as i64 - 1)))
    }),
    ("array_ndims", "anyarray", "int4", |a| match a.array(0)?.dims.len() {
        0 => Ok(Value::Null),
        n => int(n),
    }),
    ("array_dims", "anyarray", "text", |a| {
        let dims = a.array(0)?.dims;
        if dims.is_empty() {
            return Ok(Value::Null);
        }
        let shown = dims.iter().map(|(len, lower)| format!("[{lower}:{}]", *lower as i64 + *len as i64 - 1));
        Ok(Value::Text(shown.collect()))
    }),
    ("cardinality", "anyarray", "int4", |a| int(a.array(0)?.items.len())),
    ("?array_remove", "anyarray,anyelement", "anyarray", |a| {
        if a.is_null(0) {
            return Ok(Value::Null);
        }
        let mut array = a.array(0)?;
        if array.dims.len() > 1 {
            let message = "removing elements from multidimensional arrays is not supported";
            return Err(DovetailError::sql("0A000", message));
        }
        array.items.retain(|v| compare_nullable(v, a.value(1)).is_ne());
        Ok(Array::from_items(array.items).into_value())
    }),
    ("?array_replace", "anyarray,anyelement,anyelement", "anyarray", |a| {
        if a.is_null(0) {
            return Ok(Value::Null);
        }
        let mut array = a.array(0)?;
        for item in array.items.iter_mut().filter(|v| compare_nullable(v, a.value(1)).is_eq()) {
            *item = a.value(2).clone();
        }
        Ok(array.into_value())
    }),
    ("?array_position", "anyarray,anyelement;anyarray,anyelement,int4", "int4", |a| {
        if a.len() > 2 && a.is_null(2) {
            return Err(DovetailError::sql("22004", "initial position must not be null"));
        }
        let from = if a.len() > 2 { a.int(2)? } else { i64::MIN };
        let found = positions(a)?.find(|p| *p >= from);
        Ok(found.map_or(Value::Null, Value::Int64))
    }),
    ("?array_positions", "anyarray,anyelement", "int4[]", |a| match a.is_null(0) {
        true => Ok(Value::Null),
        false => Ok(Array::from_items(positions(a)?.map(Value::Int64).collect()).into_value()),
    }),
    ("?array_fill", "anyelement,int4[];anyelement,int4[],int4[]", "anyarray", fill),
    ("?~array_to_string", "anyarray,text;anyarray,text,text", "text", to_string),
    ("trim_array", "anyarray,int4", "anyarray", |a| {
        let (array, n) = (a.array(0)?, a.int(1)?);
        let len = array.dims.first().map_or(0, |d| d.0);
        if n < 0 || n as usize > len {
            let message = format!("number of elements to trim must be between 0 and {len}");
            return Err(DovetailError::sql("2202E", message));
        }
        Ok(keep_rows(array, 0..len - n as usize).into_value())
    }),
    ("array_reverse", "anyarray", "anyarray", |a| {
        let mut array = a.array(0)?;
        let size = array.dims.first().map_or(1, |d| array.items.len() / d.0);
        array.items = array.items.chunks(size).rev().flatten().cloned().collect();
        Ok(array.into_value())
    }),
    ("array_sort", "anyarray;anyarray,bool;anyarray,bool,bool", "anyarray", |a| {
        let mut array = a.array(0)?;
        let down = a.len() > 1 && a.bool(1)?;
        let nulls_first = if a.len() > 2 { a.bool(2)? } else { down };
        if array.dims.len() > 1 {
            // The parts along the first dimension are what is sorted.
            let size = array.items.len() / array.dims[0].0;
            let mut parts: Vec<Vec<Value>> = array.items.chunks(size).map(<[Value]>::to_vec).collect();
            parts.sort_by(|x, y| {
                let different = x.iter().zip(y).map(|(x, y)| compare_nullable(x, y)).find(|o| o.is_ne());
                let order = different.unwrap_or(std::cmp::Ordering::Equal);
                if down { order.reverse() } else { order }
            });
            array.items = parts.concat();
            return Ok(array.into_value());
        }
        array.items.sort_by(|x, y| match (x, y) {
            (Value::Null, _) | (_, Value::Null) if nulls_first => compare_nullable(x, y).reverse(),
            (Value::Null, _) | (_, Value::Null) => compare_nullable(x, y),
            _ if down => compare(y, x),
            _ => compare(x, y),
        });
        Ok(array.into_value())
    }),
    ("!array_shuffle", "anyarray", "anyarray", |a| {
        let mut array = a.array(0)?;
        one_dimension(&array)?;
        for i in (1..array.items.len()).rev() {
            array.items.swap(i, (a.env.random_bits() % (i as u64 + 1)) as usize);
        }
        Ok(array.into_value())
    }),
    ("!array_sample", "anyarray,int4", "anyarray", |a| {
        let (mut array, n) = (a.array(0)?, a.int(1)?);
        one_dimension(&array)?;
        if n < 0 || n as usize > array.items.len() {
            return Err(DovetailError::sql("22023", format!("sample size must be between 0 and {}", array.items.len())));
        }
        for i in 0..n as usize {
            let other = i + (a.env.random_bits() % (array.items.len() - i) as u64) as usize;
            array.items.swap(i, other);
        }
        array.items.truncate(n as usize);
        Ok(Array::from_items(array.items).into_value())
    }),
];

/// `array[index, ..]`
pub fn subscript(array: &Array, indexes: &[i64]) -> Value {
    array.position(indexes).map_or(Value::Null, |i| array.items[i].clone())
}

/// `array[low:high]` for every dimension. The result starts at 1.
pub fn slice(array: &Array, bounds: &[(Option<i64>, Option<i64>)]) -> Array {
    if bounds.len() > array.dims.len() {
        return Array::default();
    }
    let mut ranges = vec![];
    for (i, (len, lower)) in array.dims.iter().enumerate() {
        let (low, high) = bounds.get(i).copied().unwrap_or((None, None));
        let (first, last) = (*lower as i64, *lower as i64 + *len as i64 - 1);
        let (low, high) = (low.unwrap_or(first).max(first), high.unwrap_or(last).min(last));
        if low > high {
            return Array::default();
        }
        ranges.push(((low - first) as usize, (high - first) as usize));
    }
    let mut positions = vec![0];
    for ((from, to), (len, _)) in ranges.iter().zip(&array.dims) {
        positions = positions.into_iter().flat_map(|p| (*from..=*to).map(move |i| p * len + i)).collect();
    }
    Array {
        dims: ranges.iter().map(|(from, to)| (to - from + 1, 1)).collect(),
        items: positions.into_iter().map(|p| array.items[p].clone()).collect(),
    }
}

pub const SETS: &[SetDef] = &[
    // A function of information_schema that drivers use.
    ("_pg_expandarray", "anyarray", "x anyelement, n int4", |a, emit| {
        for (i, item) in a.array(0)?.items.into_iter().enumerate() {
            if !emit(vec![item, Value::Int64(i as i64 + 1)])? {
                break;
            }
        }
        Ok(())
    }),
    ("unnest", "anyarray", "unnest anyelement", |a, emit| {
        for item in a.array(0)?.items {
            if !emit(vec![item])? {
                break;
            }
        }
        Ok(())
    }),
    ("generate_subscripts", "anyarray,int4;anyarray,int4,bool", "generate_subscripts int4", |a, emit| {
        let Some((len, lower)) = dimension(a)? else { return Ok(()) };
        let down = a.len() > 2 && a.bool(2)?;
        for i in 0..len {
            let i = if down { len - 1 - i } else { i };
            if !emit(vec![Value::Int64(lower as i64 + i as i64)])? {
                break;
            }
        }
        Ok(())
    }),
];
