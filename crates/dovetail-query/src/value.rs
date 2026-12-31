//! The one rule for when two values are equal and which comes first. `=`, `IN`, joins, `GROUP BY`,
//! `DISTINCT`, `ORDER BY` and unique indexes all use it.

use std::cmp::Ordering;

use dovetail_common::{memory, Decimal, SqlType, Value};
use dovetail_json::{DjbRef, DjbTag};

use crate::array::Array;

/// Compares two values of the same type that are not NULL. Numbers of different kinds are compared
/// by their exact value.
pub fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Int64(a), Value::Int64(b)) => a.cmp(b),
        (Value::Text(a), Value::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
        (Value::Float64(a), Value::Float64(b)) => compare_floats(*a, *b),
        (Value::Decimal(a), Value::Decimal(b)) => a.cmp(b),
        (Value::Int64(a), Value::Decimal(b)) => Decimal::from_i64(*a).cmp(b),
        (Value::Decimal(a), Value::Int64(b)) => a.cmp(&Decimal::from_i64(*b)),
        (Value::Int64(a), Value::Float64(b)) => compare_int_float(*a, *b),
        (Value::Float64(a), Value::Int64(b)) => compare_int_float(*b, *a).reverse(),
        (Value::Decimal(a), Value::Float64(b)) => compare_floats(a.to_f64(), *b),
        (Value::Float64(a), Value::Decimal(b)) => compare_floats(*a, b.to_f64()),
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Timestamp(a) | Value::TimestampTz(a), Value::Timestamp(b) | Value::TimestampTz(b)) => a.cmp(b),
        (Value::Date(a), Value::Date(b)) => a.cmp(b),
        (Value::Time(a), Value::Time(b)) => a.cmp(b),
        (Value::Interval(a), Value::Interval(b)) => a.cmp(b),
        (Value::Uuid(a), Value::Uuid(b)) => a.cmp(b),
        (Value::Blob(a), Value::Blob(b)) => a.cmp(b),
        (Value::Jsonb(a), Value::Jsonb(b)) => match (DjbRef::new(a), DjbRef::new(b)) {
            // As in PostgreSQL an empty array comes before a scalar, but only if it is all of the value.
            (Ok(a), Ok(b)) => match (is_scalar(a) && b.array_len() == Some(0), is_scalar(b) && a.array_len() == Some(0)) {
                (true, _) => Ordering::Greater,
                (_, true) => Ordering::Less,
                _ => compare_json(a, b),
            },
            _ => a.cmp(b),
        },
        (Value::Array(a), Value::Array(b)) => compare_arrays(a, b),
        _ => rank(a).cmp(&rank(b)),
    }
}

fn is_scalar(json: DjbRef<'_>) -> bool {
    !matches!(json.tag(), DjbTag::Array | DjbTag::Object)
}

/// `compare` where NULL comes after all other values and is equal to itself.
pub fn compare_nullable(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => Ordering::Greater,
        (_, Value::Null) => Ordering::Less,
        _ => compare(a, b),
    }
}

/// The order in which values are sorted, as positions. `compare` compares the rows at two positions
/// and `hints` are numbers in the same order, which decide most comparisons without looking at them.
pub fn sorted_positions(hints: Vec<u64>, compare: impl Fn(usize, usize) -> Ordering) -> Vec<usize> {
    let mut order: Vec<(u64, usize)> = hints.into_iter().zip(0..).collect();
    // The position makes the order of equal rows the one in which they came.
    order.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(a.1, b.1)).then(a.1.cmp(&b.1)));
    order.into_iter().map(|(_, position)| position).collect()
}

/// A number for every value, so that a smaller number means that the value comes first. Values with
/// the same number can still differ. All are 0 if the values have several types.
pub fn sort_hints<'v>(values: impl ExactSizeIterator<Item = &'v Value>, descending: bool, nulls_first: bool) -> Vec<u64> {
    let mut hints = Vec::with_capacity(values.len());
    let count = values.len();
    let mut ty = None;
    for value in values {
        let of_int = |n: i64| (n ^ i64::MIN) as u64;
        let hint = match value {
            Value::Null => {
                hints.push(if nulls_first { 0 } else { u64::MAX });
                continue;
            }
            Value::Int64(n) | Value::Timestamp(n) | Value::TimestampTz(n) => of_int(*n),
            Value::Float64(x) => match x {
                x if x.is_nan() => u64::MAX,
                x if *x == 0.0 => 1 << 63,
                x if *x < 0.0 => !x.to_bits(),
                x => x.to_bits() | 1 << 63,
            },
            Value::Text(s) => {
                let mut start = [0; 8];
                let len = s.len().min(8);
                start[..len].copy_from_slice(&s.as_bytes()[..len]);
                u64::from_be_bytes(start)
            }
            _ => return vec![0; count],
        };
        let own = std::mem::discriminant(value);
        if *ty.get_or_insert(own) != own {
            return vec![0; count];
        }
        hints.push(if descending { !hint } else { hint });
    }
    hints
}

fn rank(v: &Value) -> u8 {
    v.data_type().map_or(255, |t| t as u8)
}

/// NaN is equal to itself and greater than all other numbers, and there is only one zero.
pub fn compare_floats(a: f64, b: f64) -> Ordering {
    a.partial_cmp(&b).unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
}

fn compare_int_float(a: i64, b: f64) -> Ordering {
    if b.is_nan() || b >= 9_223_372_036_854_775_808.0 {
        return Ordering::Less;
    }
    if b < -9_223_372_036_854_775_808.0 {
        return Ordering::Greater;
    }
    let whole = b.trunc();
    a.cmp(&(whole as i64)).then_with(|| compare_floats(0.0, b - whole))
}

fn compare_arrays(a: &[u8], b: &[u8]) -> Ordering {
    // Only arrays of older files need the type, and both have the same one here.
    let (Ok(a), Ok(b)) = (Array::read(a, &SqlType::Text), Array::read(b, &SqlType::Text)) else { return a.cmp(b) };
    for (x, y) in a.items.iter().zip(&b.items) {
        let order = compare_nullable(x, y);
        if order.is_ne() {
            return order;
        }
    }
    a.items.len().cmp(&b.items.len()).then_with(|| a.dims.len().cmp(&b.dims.len())).then_with(|| a.dims.cmp(&b.dims))
}

/// PostgreSQL's order: null, string, number, boolean, array, object.
pub(crate) fn compare_json(a: DjbRef<'_>, b: DjbRef<'_>) -> Ordering {
    let rank = |tag| match tag {
        DjbTag::Null => 0,
        DjbTag::String => 1,
        DjbTag::Int64 | DjbTag::Float64 => 2,
        DjbTag::False | DjbTag::True => 3,
        DjbTag::Array => 4,
        DjbTag::Object => 5,
    };
    let (x, y) = (a.tag(), b.tag());
    match (x, y) {
        (DjbTag::String, DjbTag::String) => a.as_str().cmp(&b.as_str()),
        (DjbTag::Int64, DjbTag::Int64) => a.as_i64().cmp(&b.as_i64()),
        _ if rank(x) == 2 && rank(y) == 2 => compare(&json_number(a), &json_number(b)),
        (DjbTag::Array, DjbTag::Array) => {
            let by_length = a.array_len().cmp(&b.array_len());
            let items = a.array_iter().into_iter().flatten().zip(b.array_iter().into_iter().flatten());
            items.map(|(x, y)| compare_json(x, y)).fold(by_length, Ordering::then)
        }
        (DjbTag::Object, DjbTag::Object) => {
            let by_length = a.object_len().cmp(&b.object_len());
            let entries = a.object_entries().into_iter().flatten().zip(b.object_entries().into_iter().flatten());
            entries
                .map(|((ka, va), (kb, vb))| ka.cmp(&kb).then_with(|| compare_json(va, vb)))
                .fold(by_length, Ordering::then)
        }
        _ => rank(x).cmp(&rank(y)).then_with(|| (x == DjbTag::True).cmp(&(y == DjbTag::True))),
    }
}

/// A number as a decimal, or as a float if it has too many digits.
pub fn json_number(v: DjbRef<'_>) -> Value {
    match (v.as_i64(), v.number_text()) {
        (Some(n), _) => Value::Int64(n),
        (_, Some(text)) => match Decimal::parse_str(&text) {
            Ok(d) => Value::Decimal(d),
            Err(_) => Value::Float64(v.as_f64().unwrap_or(0.0)),
        },
        _ => Value::Null,
    }
}

/// Appends bytes that are the same for two values exactly if [`compare`] finds them equal. All
/// numbers of a column must have the same type. NULL has bytes of its own.
pub fn push_key(value: &Value, out: &mut Vec<u8>) {
    let mut fixed = |tag: u8, bytes: &[u8]| {
        out.push(tag);
        out.extend_from_slice(bytes);
    };
    match value {
        Value::Null => fixed(0, &[]),
        Value::Bool(b) => fixed(1, &[*b as u8]),
        Value::Int64(n) => fixed(2, &n.to_le_bytes()),
        Value::Float64(n) => fixed(3, &float_key(*n)),
        Value::Decimal(d) => {
            let d = d.normalize();
            match d.to_bytes_16() {
                Some(bytes) => fixed(4, &bytes),
                None => push_bytes(16, &d.to_bytes(), out),
            }
        }
        Value::Timestamp(t) | Value::TimestampTz(t) => fixed(5, &t.to_le_bytes()),
        Value::Date(d) => fixed(6, &d.to_le_bytes()),
        Value::Time(t) => fixed(7, &t.to_le_bytes()),
        Value::Interval(i) => fixed(8, &i.total_micros().to_le_bytes()),
        Value::Uuid(u) => fixed(9, u),
        Value::Text(s) => push_bytes(10, s.as_bytes(), out),
        Value::Blob(b) => push_bytes(11, b, out),
        Value::Jsonb(b) => match DjbRef::new(b) {
            Ok(json) => {
                out.push(12);
                push_json_key(json, out);
            }
            Err(_) => push_bytes(13, b, out),
        },
        Value::Array(b) => match Array::read(b, &SqlType::Text) {
            Ok(array) => {
                out.push(14);
                out.extend((array.dims.len() as u32).to_le_bytes());
                for (len, lower) in &array.dims {
                    out.extend((*len as u32).to_le_bytes());
                    out.extend(lower.to_le_bytes());
                }
                array.items.iter().for_each(|item| push_key(item, out));
            }
            Err(_) => push_bytes(15, b, out),
        },
    }
}

/// If [`read_key`] gives exactly this value back. Of others, equal ones can look different, such as 1.0 and 1.00.
pub(crate) fn is_in_key(value: &Value) -> bool {
    use Value::*;
    matches!(value, Null | Bool(_) | Int64(_) | Date(_) | Time(_) | Uuid(_) | Text(_))
}

/// Takes the first value out of a key that [`push_key`] has made of values for which [`is_in_key`] holds.
pub(crate) fn read_key(key: &mut &[u8]) -> Option<Value> {
    fn take<const N: usize>(key: &mut &[u8]) -> Option<[u8; N]> {
        let (first, rest) = key.split_first_chunk::<N>()?;
        *key = rest;
        Some(*first)
    }
    let [tag] = take(key)?;
    Some(match tag {
        0 => Value::Null,
        1 => Value::Bool(take(key)? == [1]),
        2 => Value::Int64(i64::from_le_bytes(take(key)?)),
        6 => Value::Date(i32::from_le_bytes(take(key)?)),
        7 => Value::Time(i64::from_le_bytes(take(key)?)),
        9 => Value::Uuid(take(key)?),
        10 => {
            let len = u32::from_le_bytes(take(key)?) as usize;
            let (text, rest) = key.split_at_checked(len)?;
            *key = rest;
            Value::Text(std::str::from_utf8(text).ok()?.to_owned())
        }
        _ => return None,
    })
}

fn push_bytes(tag: u8, bytes: &[u8], out: &mut Vec<u8>) {
    out.push(tag);
    out.extend((bytes.len() as u32).to_le_bytes());
    out.extend(bytes);
}

fn float_key(n: f64) -> [u8; 8] {
    let n = if n.is_nan() { f64::NAN } else if n == 0.0 { 0.0 } else { n };
    n.to_le_bytes()
}

fn push_json_key(json: DjbRef<'_>, out: &mut Vec<u8>) {
    match json.tag() {
        DjbTag::Null => out.push(0),
        DjbTag::False => out.push(1),
        DjbTag::True => out.push(2),
        DjbTag::Int64 | DjbTag::Float64 => {
            // `1.0` is equal to `1`.
            let text = json.number_text().unwrap_or_default();
            let digits = match text.contains('.') {
                true => text.trim_end_matches('0').trim_end_matches('.'),
                false => &text,
            };
            push_bytes(3, digits.as_bytes(), out);
        }
        DjbTag::String => push_bytes(5, json.as_str().unwrap_or("").as_bytes(), out),
        DjbTag::Array => {
            out.push(6);
            out.extend((json.array_len().unwrap_or(0) as u32).to_le_bytes());
            json.array_iter().into_iter().flatten().for_each(|item| push_json_key(item, out));
        }
        DjbTag::Object => {
            out.push(7);
            out.extend((json.object_len().unwrap_or(0) as u32).to_le_bytes());
            for (key, item) in json.object_entries().into_iter().flatten() {
                out.extend(key.to_le_bytes());
                push_json_key(item, out);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use dovetail_common::Interval;
    use dovetail_json::{parse_json_to_djb, JsonKeyDict};

    use super::*;

    /// Lists of values in ascending order, those that are equal in one group.
    #[test]
    fn keys_are_equal_exactly_if_values_are() {
        let dict = JsonKeyDict::new();
        let json = |s: &str| Value::Jsonb(parse_json_to_djb(s, &dict).unwrap());
        let number = |s: &str| Value::Decimal(Decimal::parse_str(s).unwrap());
        let array = |items: &[i64]| Array::from_items(items.iter().map(|n| Value::Int64(*n)).collect()).into_value();
        let float = Value::Float64;
        let interval = |m, d, t| Value::Interval(Interval::new(m, d, t));
        let lists: Vec<Vec<Vec<Value>>> = vec![
            vec![vec![float(f64::NEG_INFINITY)], vec![float(-0.0), float(0.0)], vec![float(1.5)], vec![float(f64::NAN), float(-f64::NAN)]],
            vec![vec![number("-1")], vec![number("1.50"), number("1.5")], vec![number("1.51")]],
            vec![vec![interval(0, 29, 0)], vec![interval(1, 0, 0), interval(0, 30, 0)], vec![interval(1, 0, 1)]],
            vec![vec![Value::Text("".into())], vec![Value::Text("Z".into())], vec![Value::Text("a".into())], vec![Value::Text("é".into())]],
            vec![vec![array(&[])], vec![array(&[1])], vec![array(&[1, 2])], vec![array(&[2])]],
            vec![vec![json("null")], vec![json("\"b\"")], vec![json("1"), json("1.0")], vec![json("1.5")], vec![json("false")],
                 vec![json("true")], vec![json("[2]")], vec![json("[1,1]")], vec![json("{\"a\":1,\"b\":2}"), json("{\"b\":2,\"a\":1.0}")]],
        ];
        for list in lists {
            let flat: Vec<(usize, &Value)> = list.iter().enumerate().flat_map(|(i, g)| g.iter().map(move |v| (i, v))).collect();
            for (i, a) in &flat {
                for (j, b) in &flat {
                    assert_eq!(compare(a, b), i.cmp(j), "{a:?} and {b:?}");
                    let key = |v| {
                        let mut out = vec![];
                        push_key(v, &mut out);
                        out
                    };
                    assert_eq!(key(a) == key(b), i == j, "{a:?} and {b:?}");
                }
            }
        }
    }

    #[test]
    fn integers_are_compared_with_floats_exactly() {
        assert_eq!(compare(&Value::Int64(i64::MAX), &Value::Float64(9_223_372_036_854_775_808.0)), Ordering::Less);
        assert_eq!(compare(&Value::Int64(9_007_199_254_740_993), &Value::Float64(9_007_199_254_740_992.0)), Ordering::Greater);
        assert_eq!(compare(&Value::Int64(-1), &Value::Float64(-1.5)), Ordering::Greater);
        assert_eq!(compare(&Value::Int64(1), &Value::Float64(f64::NAN)), Ordering::Less);
    }
}

// ---------------------------------------------------------------------------------------------
// Hash tables with the keys of `push_key`
// ---------------------------------------------------------------------------------------------

/// Numbers for keys, from 0 in the order in which they came. All keys lie in one piece of memory, so
/// that millions of them need little more than their bytes.
#[derive(Default)]
pub struct KeyTable {
    /// The upper half is a part of the hash, the lower half the number + 1. 0 is a free place.
    slots: Vec<u64>,
    bytes: Vec<u8>,
    len: usize,
    /// How long the first key is. Most tables have only keys of one length.
    width: usize,
    /// Where each key ends, from the first one with another length on.
    ends: Vec<usize>,
}

impl Drop for KeyTable {
    fn drop(&mut self) {
        memory::taken(self.bytes.capacity() + (self.slots.capacity() + self.ends.capacity()) * 8);
    }
}

impl KeyTable {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// About the memory that it takes.
    pub fn size(&self) -> usize {
        self.bytes.len() + (self.slots.len() + self.ends.len()) * 8
    }

    #[inline]
    pub fn key(&self, number: usize) -> &[u8] {
        if self.ends.is_empty() {
            return &self.bytes[number * self.width..][..self.width];
        }
        let start = if number == 0 { 0 } else { self.ends[number - 1] };
        &self.bytes[start..self.ends[number]]
    }

    /// The number of a key, or the place in `slots` for it.
    #[inline]
    fn find(&self, hash: u32, key: &[u8]) -> Result<usize, usize> {
        let mask = self.slots.len() - 1;
        let mut at = hash as usize & mask;
        loop {
            let slot = self.slots[at];
            if slot == 0 {
                return Err(at);
            }
            if (slot >> 32) as u32 == hash {
                let number = (slot as u32 - 1) as usize;
                if self.key(number) == key {
                    return Ok(number);
                }
            }
            at = (at + 1) & mask;
        }
    }

    pub fn get(&self, key: &[u8]) -> Option<usize> {
        self.get_hashed(hash_key(key), key)
    }

    /// Like `get` for a key whose hash is known.
    #[inline]
    pub(crate) fn get_hashed(&self, hash: u32, key: &[u8]) -> Option<usize> {
        if self.slots.is_empty() { None } else { self.find(hash, key).ok() }
    }

    /// The number of a key, and if it is new.
    #[inline]
    pub fn add(&mut self, key: &[u8]) -> (usize, bool) {
        if (self.len + 1) * 3 > self.slots.len() * 2 {
            self.grow();
        }
        let hash = hash_key(key);
        match self.find(hash, key) {
            Ok(number) => (number, false),
            Err(at) => {
                let number = self.len;
                if number == 0 {
                    self.width = key.len();
                } else if key.len() != self.width && self.ends.is_empty() {
                    self.ends = (1..=number).map(|n| n * self.width).collect();
                }
                self.bytes.extend_from_slice(key);
                if !self.ends.is_empty() {
                    self.ends.push(self.bytes.len());
                }
                self.len += 1;
                self.slots[at] = (hash as u64) << 32 | (number as u64 + 1);
                (number, true)
            }
        }
    }

    /// If the key is new.
    #[inline]
    pub fn insert(&mut self, key: &[u8]) -> bool {
        self.add(key).1
    }

    #[cold]
    fn grow(&mut self) {
        // The numbers in the slots have 32 bits, and so has the hash that gives the places.
        assert!(self.len < 1 << 31, "too many keys in a hash table");
        let size = (self.slots.len() * 2).max(4);
        let old = std::mem::replace(&mut self.slots, vec![0; size]);
        for slot in old.into_iter().filter(|s| *s != 0) {
            let mut at = (slot >> 32) as usize & (size - 1);
            while self.slots[at] != 0 {
                at = (at + 1) & (size - 1);
            }
            self.slots[at] = slot;
        }
    }
}

/// Hashes short keys much faster than the standard library, with a secret of this process, so that
/// nobody can choose values that all end in the same place.
#[inline]
pub(crate) fn hash_key(key: &[u8]) -> u32 {
    static SECRET: std::sync::OnceLock<[u64; 2]> = std::sync::OnceLock::new();
    let [mut state, secret] = *SECRET.get_or_init(|| {
        use std::hash::{BuildHasher, RandomState};
        let random = RandomState::new();
        [random.hash_one(1), random.hash_one(2) | 1]
    });
    let mut mix = |word: u64| {
        let product = (state ^ word) as u128 * (secret ^ word.rotate_left(32) ^ 0x9E37_79B9_7F4A_7C15) as u128;
        state = (product as u64) ^ ((product >> 64) as u64) ^ word.wrapping_mul(secret);
    };
    let mut chunks = key.chunks_exact(8);
    for chunk in &mut chunks {
        mix(u64::from_le_bytes(chunk.try_into().unwrap()));
    }
    let mut word = [0; 8];
    let rest = chunks.remainder();
    word[..rest.len()].copy_from_slice(rest);
    mix(u64::from_le_bytes(word));
    mix(key.len() as u64);
    let product = state as u128 * 0xE703_7ED1_A0B4_28DB;
    ((product as u64) ^ ((product >> 64) as u64)) as u32
}

#[cfg(test)]
mod key_table_tests {
    use super::*;

    #[test]
    fn hints_have_the_order_of_the_values() {
        let text = |s: &str| Value::Text(s.into());
        let floats = [f64::NEG_INFINITY, -2.5, -1.0, -1e-300, 0.0, -0.0, 5e-324, 1.0, 1.5, f64::INFINITY, f64::NAN, -f64::NAN];
        let columns: [Vec<Value>; 5] = [
            [i64::MIN, -1, 0, 1, 7, i64::MAX].map(Value::Int64).into(),
            floats.map(Value::Float64).into(),
            ["", "\0", "a", "a\0", "ab", "abcdefgh", "abcdefghi", "abcdefgz", "z", "ğ", "ş"].map(text).into(),
            vec![Value::Int64(5), Value::Decimal(Decimal::from_i64(3)), Value::Float64(4.0)],
            vec![Value::Date(3), Value::Date(1)],
        ];
        for mut column in columns {
            column.push(Value::Null);
            for (descending, nulls_first) in [(false, false), (false, true), (true, false), (true, true)] {
                let hints = sort_hints(column.iter(), descending, nulls_first);
                for (a, x) in column.iter().zip(&hints) {
                    for (b, y) in column.iter().zip(&hints) {
                        let order = match (a, b) {
                            (Value::Null, Value::Null) => Ordering::Equal,
                            (Value::Null, _) => if nulls_first { Ordering::Less } else { Ordering::Greater },
                            (_, Value::Null) => if nulls_first { Ordering::Greater } else { Ordering::Less },
                            _ if descending => compare(b, a),
                            _ => compare(a, b),
                        };
                        assert!(x == y || x.cmp(y) == order, "{a:?} {b:?} {descending} {nulls_first}");
                    }
                }
            }
        }
    }

    #[test]
    fn numbers_keys_as_they_came() {
        let mut table = KeyTable::default();
        assert_eq!(table.get(b"x"), None);
        let key = |i: usize| i.to_string().repeat(i % 5);
        let mut known: Vec<String> = vec![];
        for i in 0..20_000 {
            let key = key(i % 15_000);
            let expected = known.iter().position(|k| *k == key).filter(|_| i < 500);
            let (number, is_new) = table.add(key.as_bytes());
            if is_new {
                assert_eq!(number, known.len());
                known.push(key);
            } else {
                assert_eq!(known[number], key);
                assert!(i >= 500 || expected == Some(number));
            }
        }
        assert_eq!(table.len(), known.len());
        for (i, k) in known.iter().enumerate() {
            assert_eq!((table.get(k.as_bytes()), table.key(i)), (Some(i), k.as_bytes()));
        }
        assert_eq!(table.get(b"no"), None);
    }
}
