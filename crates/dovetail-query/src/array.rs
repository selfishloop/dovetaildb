//! The contents of [`Value::Array`]: items of one type in any number of dimensions.

use dovetail_common::{Decimal, DovetailError, Interval, Result, SqlType, Value};
use dovetail_json::{DjbRef, DjbTag};

/// The first byte of an array. Older files hold arrays as JSON, whose first byte is below 16.
const MARK: u8 = 0xA1;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Array {
    /// Length and lower bound of every dimension, none for an empty array.
    pub dims: Vec<(usize, i32)>,
    pub items: Vec<Value>,
}

fn corrupt() -> DovetailError {
    DovetailError::Corruption("invalid array".into())
}

impl Array {
    pub fn from_items(items: Vec<Value>) -> Array {
        let dims = if items.is_empty() { vec![] } else { vec![(items.len(), 1)] };
        Array { dims, items }
    }

    /// `ARRAY[a, b]` of arrays, which must all have the same dimensions.
    pub fn nest(arrays: Vec<Array>) -> Result<Array> {
        let Some(first) = arrays.first() else { return Ok(Array::default()) };
        if arrays.iter().any(|a| a.dims != first.dims) {
            let message = "multidimensional arrays must have array expressions with matching dimensions";
            return Err(DovetailError::sql("2202E", message));
        }
        if first.dims.is_empty() {
            return Ok(Array::default());
        }
        let mut dims = vec![(arrays.len(), 1)];
        dims.extend(&first.dims);
        Ok(Array { dims, items: arrays.into_iter().flat_map(|a| a.items).collect() })
    }

    pub fn into_value(self) -> Value {
        let mut out = vec![MARK, self.dims.len() as u8];
        for (len, lower) in &self.dims {
            out.extend((*len as u32).to_le_bytes());
            out.extend(lower.to_le_bytes());
        }
        for item in &self.items {
            write_value(item, &mut out);
        }
        Value::Array(out)
    }

    /// `item` is the type of the items, which arrays from older files do not say.
    pub fn read(bytes: &[u8], item: &SqlType) -> Result<Array> {
        if bytes.first() != Some(&MARK) {
            return read_old(DjbRef::new(bytes)?, item);
        }
        let mut input = Input(&bytes[1..]);
        let mut dims = vec![];
        for _ in 0..input.take::<1>()?[0] {
            dims.push((u32::from_le_bytes(input.take()?) as usize, i32::from_le_bytes(input.take()?)));
        }
        let count = if dims.is_empty() { 0 } else { dims.iter().map(|d| d.0).product() };
        let mut items = Vec::with_capacity(count.min(bytes.len()));
        for _ in 0..count {
            items.push(read_value(&mut input)?);
        }
        Ok(Array { dims, items })
    }

    /// The position in `items` of `[index]..`, if all indexes are inside the array.
    pub fn position(&self, indexes: &[i64]) -> Option<usize> {
        if indexes.len() != self.dims.len() {
            return None;
        }
        let mut at = 0;
        for (index, (len, lower)) in indexes.iter().zip(&self.dims) {
            let offset = usize::try_from(index.checked_sub(*lower as i64)?).ok().filter(|i| i < len)?;
            at = at * len + offset;
        }
        Some(at)
    }
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn slice(&mut self, len: usize) -> Result<&'a [u8]> {
        if len > self.0.len() {
            return Err(corrupt());
        }
        let (head, tail) = self.0.split_at(len);
        self.0 = tail;
        Ok(head)
    }

    fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
        Ok(self.slice(N)?.try_into().unwrap())
    }
}

fn write_value(value: &Value, out: &mut Vec<u8>) {
    let mut bytes = |tag: u8, b: &[u8]| {
        out.push(tag);
        out.extend((b.len() as u32).to_le_bytes());
        out.extend(b);
    };
    match value {
        Value::Text(s) => return bytes(10, s.as_bytes()),
        Value::Blob(b) => return bytes(11, b),
        Value::Jsonb(b) => return bytes(12, b),
        Value::Array(b) => return bytes(13, b),
        _ => {}
    }
    match value {
        Value::Null => out.push(0),
        Value::Bool(b) => out.extend([1, *b as u8]),
        Value::Int64(n) => {
            out.push(2);
            out.extend(n.to_le_bytes());
        }
        Value::Float64(n) => {
            out.push(3);
            out.extend(n.to_le_bytes());
        }
        Value::Decimal(d) => match d.to_bytes_16() {
            Some(bytes) => {
                out.push(4);
                out.extend(bytes);
            }
            None => return bytes(15, &d.to_bytes()),
        },
        Value::Timestamp(t) => {
            out.push(5);
            out.extend(t.to_le_bytes());
        }
        Value::TimestampTz(t) => {
            out.push(6);
            out.extend(t.to_le_bytes());
        }
        Value::Date(d) => {
            out.push(7);
            out.extend(d.to_le_bytes());
        }
        Value::Time(t) => {
            out.push(8);
            out.extend(t.to_le_bytes());
        }
        Value::Uuid(u) => {
            out.push(9);
            out.extend(u);
        }
        Value::Interval(i) => {
            out.push(14);
            out.extend(i.to_bytes());
        }
        Value::Text(_) | Value::Blob(_) | Value::Jsonb(_) | Value::Array(_) => unreachable!(),
    }
}

fn read_value(input: &mut Input<'_>) -> Result<Value> {
    let tag = input.take::<1>()?[0];
    Ok(match tag {
        0 => Value::Null,
        1 => Value::Bool(input.take::<1>()?[0] != 0),
        2 => Value::Int64(i64::from_le_bytes(input.take()?)),
        3 => Value::Float64(f64::from_le_bytes(input.take()?)),
        4 => Value::Decimal(Decimal::from_bytes_16(&input.take::<16>()?)),
        5 => Value::Timestamp(i64::from_le_bytes(input.take()?)),
        6 => Value::TimestampTz(i64::from_le_bytes(input.take()?)),
        7 => Value::Date(i32::from_le_bytes(input.take()?)),
        8 => Value::Time(i64::from_le_bytes(input.take()?)),
        9 => Value::Uuid(input.take()?),
        14 => Value::Interval(Interval::from_bytes(input.take()?)),
        10..=13 | 15 => {
            let len = u32::from_le_bytes(input.take()?) as usize;
            let bytes = input.slice(len)?;
            match tag {
                10 => Value::Text(std::str::from_utf8(bytes).map_err(|_| corrupt())?.to_owned()),
                11 => Value::Blob(bytes.to_vec()),
                12 => Value::Jsonb(bytes.to_vec()),
                15 => Value::Decimal(Decimal::from_bytes(bytes)?),
                _ => Value::Array(bytes.to_vec()),
            }
        }
        _ => return Err(corrupt()),
    })
}

/// An array of a file from before arrays had types: JSON whose strings hold what JSON cannot.
fn read_old(json: DjbRef<'_>, item: &SqlType) -> Result<Array> {
    let Some(values) = json.array_iter() else { return Err(corrupt()) };
    let mut arrays = vec![];
    let mut items = vec![];
    for value in values {
        match value.tag() {
            DjbTag::Array => arrays.push(read_old(value, item)?),
            DjbTag::Null => items.push(Value::Null),
            DjbTag::False => items.push(Value::Bool(false)),
            DjbTag::True => items.push(Value::Bool(true)),
            DjbTag::Object => items.push(Value::Jsonb(value.as_bytes().to_vec())),
            DjbTag::Int64 | DjbTag::Float64 | DjbTag::String => {
                let text = match (value.as_i64(), value.as_f64(), value.as_str()) {
                    (_, _, Some(s)) => s.to_owned(),
                    (Some(n), _, _) if value.tag() == DjbTag::Int64 => n.to_string(),
                    (_, n, _) => crate::text::float8(n.unwrap_or(0.0)),
                };
                // JSON items need the keys of the database, but only objects have any.
                items.push(match item {
                    SqlType::Json | SqlType::Jsonb => Value::Jsonb(value.as_bytes().to_vec()),
                    _ => crate::cast::parse_plain(&text, item)?,
                });
            }
        }
    }
    if arrays.is_empty() {
        Ok(Array::from_items(items))
    } else {
        Array::nest(arrays)
    }
}

#[cfg(test)]
mod tests {
    use dovetail_json::{parse_json_to_djb, JsonKeyDict};

    use super::*;

    #[test]
    fn arrays_keep_the_types_of_their_items() {
        let items = vec![
            Value::Null,
            Value::Decimal(Decimal::parse_str("1.50").unwrap()),
            Value::Text("a".into()),
            Value::Interval(Interval::new(1, 2, 3)),
            Value::Date(5),
            Value::Blob(vec![0, 1]),
        ];
        let array = Array::from_items(items);
        let nested = Array::nest(vec![array.clone(), array]).unwrap();
        let Value::Array(bytes) = nested.clone().into_value() else { panic!() };
        assert_eq!(Array::read(&bytes, &SqlType::Text).unwrap(), nested);
        assert_eq!(nested.position(&[2, 1]), Some(6));
        assert_eq!(nested.position(&[3, 1]), None);
        for len in 0..bytes.len() {
            assert!(Array::read(&bytes[..len], &SqlType::Text).is_err());
        }
    }

    #[test]
    fn reads_arrays_of_older_files() {
        let old = parse_json_to_djb("[[1,2],[3,null]]", &JsonKeyDict::new()).unwrap();
        let array = Array::read(&old, &SqlType::Int4).unwrap();
        assert_eq!(array.dims, [(2, 1), (2, 1)]);
        assert_eq!(array.items, [Value::Int64(1), Value::Int64(2), Value::Int64(3), Value::Null]);
        let old = parse_json_to_djb("[1.5]", &JsonKeyDict::new()).unwrap();
        let array = Array::read(&old, &SqlType::Numeric(None)).unwrap();
        assert_eq!(array.items, [Value::Decimal(Decimal::parse_str("1.5").unwrap())]);
    }
}
