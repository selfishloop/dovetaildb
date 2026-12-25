//! Rows that a statement keeps, in few bytes, and in a temporary file when there are many.

use std::fs::File;

use dovetail_common::spill::{read_at, temporary_file, write_at};
use dovetail_common::{Decimal, DovetailError, Interval, Result, Value};

use crate::plan::Row;

/// How much is collected before it is written to the file, and how much is read at once.
const CHUNK: usize = 64 << 10;
/// The place of one row in so many is known.
const MARK: usize = 64;

fn push_number(mut n: u64, out: &mut Vec<u8>) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn push_value(value: &Value, out: &mut Vec<u8>) {
    let mut fixed = |tag: u8, bytes: &[u8]| {
        out.push(tag);
        out.extend_from_slice(bytes);
    };
    let (tag, bytes) = match value {
        Value::Null => return fixed(0, &[]),
        Value::Bool(b) => return fixed(1 + *b as u8, &[]),
        Value::Int64(n) => {
            out.push(3);
            return push_number((n << 1 ^ n >> 63) as u64, out);
        }
        Value::Float64(n) => return fixed(4, &n.to_le_bytes()),
        Value::Timestamp(t) => return fixed(5, &t.to_le_bytes()),
        Value::TimestampTz(t) => return fixed(6, &t.to_le_bytes()),
        Value::Time(t) => return fixed(7, &t.to_le_bytes()),
        Value::Date(d) => return fixed(8, &d.to_le_bytes()),
        Value::Uuid(u) => return fixed(9, u),
        Value::Interval(i) => {
            fixed(10, &i.months.to_le_bytes());
            out.extend_from_slice(&i.days.to_le_bytes());
            return out.extend_from_slice(&i.micros.to_le_bytes());
        }
        Value::Decimal(d) => match d.to_bytes_16() {
            Some(bytes) => return fixed(11, &bytes),
            None => {
                let bytes = d.to_bytes();
                out.push(12);
                push_number(bytes.len() as u64, out);
                return out.extend(bytes);
            }
        },
        Value::Text(s) => (13, s.as_bytes()),
        Value::Blob(b) => (14, &b[..]),
        Value::Jsonb(b) => (15, &b[..]),
        Value::Array(b) => (16, &b[..]),
    };
    out.push(tag);
    push_number(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// Adds the bytes of a row to `out`.
pub(crate) fn push_row<'v>(values: impl Iterator<Item = &'v Value>, out: &mut Vec<u8>) {
    values.for_each(|v| push_value(v, out));
}

fn damaged() -> DovetailError {
    DovetailError::sql("XX001", "a temporary file has been damaged")
}

/// Takes values from the bytes of a row.
pub(crate) struct Values<'a>(pub &'a [u8]);

impl<'a> Values<'a> {
    #[inline]
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let (first, rest) = self.0.split_at_checked(count).ok_or_else(damaged)?;
        self.0 = rest;
        Ok(first)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| damaged())
    }

    #[inline]
    fn number(&mut self) -> Result<u64> {
        let mut n = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.take(1)?[0];
            n |= ((byte & 0x7F) as u64) << shift;
            if byte < 0x80 {
                return Ok(n);
            }
        }
        Err(damaged())
    }

    fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.number()?;
        self.take(usize::try_from(len).map_err(|_| damaged())?)
    }

    #[inline]
    pub fn value(&mut self) -> Result<Value> {
        Ok(match self.take(1)?[0] {
            0 => Value::Null,
            1 => Value::Bool(false),
            2 => Value::Bool(true),
            3 => {
                let n = self.number()?;
                Value::Int64((n >> 1) as i64 ^ -((n & 1) as i64))
            }
            4 => Value::Float64(f64::from_le_bytes(self.fixed()?)),
            5 => Value::Timestamp(i64::from_le_bytes(self.fixed()?)),
            6 => Value::TimestampTz(i64::from_le_bytes(self.fixed()?)),
            7 => Value::Time(i64::from_le_bytes(self.fixed()?)),
            8 => Value::Date(i32::from_le_bytes(self.fixed()?)),
            9 => Value::Uuid(self.fixed()?),
            10 => {
                let (months, days) = (i32::from_le_bytes(self.fixed()?), i32::from_le_bytes(self.fixed()?));
                Value::Interval(Interval { months, days, micros: i64::from_le_bytes(self.fixed()?) })
            }
            11 => Value::Decimal(Decimal::from_bytes_16(&self.fixed()?)),
            12 => Value::Decimal(Decimal::from_bytes(self.bytes()?)?),
            13 => Value::Text(std::str::from_utf8(self.bytes()?).map_err(|_| damaged())?.to_owned()),
            14 => Value::Blob(self.bytes()?.to_vec()),
            15 => Value::Jsonb(self.bytes()?.to_vec()),
            16 => Value::Array(self.bytes()?.to_vec()),
            _ => return Err(damaged()),
        })
    }
}

/// About the memory that a row takes as values.
pub(crate) fn size_of_row(row: &Row) -> usize {
    let unused = (row.capacity() - row.len()) * std::mem::size_of::<Value>();
    std::mem::size_of::<Row>() + 16 + unused + size_of_values(row)
}

pub(crate) fn size_of_values(values: &[Value]) -> usize {
    let own = |v: &Value| match v {
        Value::Text(s) => s.capacity() + 16,
        Value::Blob(b) | Value::Jsonb(b) | Value::Array(b) => b.capacity() + 16,
        _ => 0,
    };
    std::mem::size_of_val(values) + values.iter().map(own).sum::<usize>()
}

/// Rows that are added at the end and read from any place.
pub struct RowStore {
    /// What comes after the first `in_file` bytes.
    tail: Vec<u8>,
    in_file: u64,
    file: Option<File>,
    /// Where every row starts whose number can be divided by `MARK`.
    marks: Vec<u64>,
    len: usize,
    /// How many bytes stay in memory before there is a file.
    limit: usize,
}

/// A place between two rows of a store.
#[derive(Default)]
pub struct Place {
    at: u64,
    /// A part of the file, which starts at `from`.
    part: Vec<u8>,
    from: u64,
}

impl RowStore {
    pub fn new(limit: usize) -> RowStore {
        RowStore { tail: vec![], in_file: 0, file: None, marks: vec![], len: 0, limit }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes of all rows.
    pub(crate) fn size(&self) -> u64 {
        self.in_file + self.tail.len() as u64
    }

    pub fn push<'v>(&mut self, values: impl Iterator<Item = &'v Value>) -> Result<()> {
        self.push_with(|out| push_row(values, out))
    }

    /// Adds a row that is there as bytes.
    pub(crate) fn push_bytes(&mut self, row: &[u8]) -> Result<()> {
        self.push_with(|out| out.extend_from_slice(row))
    }

    #[inline]
    fn push_with(&mut self, add: impl FnOnce(&mut Vec<u8>)) -> Result<()> {
        let limit = if self.file.is_some() { CHUNK } else { self.limit };
        if self.tail.len() >= limit {
            self.write()?;
        }
        if self.len % MARK == 0 {
            self.marks.push(self.size());
        }
        // The length stands in front, in four bytes, because it is known last.
        let start = self.tail.len();
        self.tail.extend_from_slice(&[0; 4]);
        add(&mut self.tail);
        let len = u32::try_from(self.tail.len() - start - 4).map_err(|_| DovetailError::sql("54000", "a row is too long"))?;
        self.tail[start..start + 4].copy_from_slice(&len.to_le_bytes());
        self.len += 1;
        Ok(())
    }

    #[cold]
    fn write(&mut self) -> Result<()> {
        let file = match &mut self.file {
            Some(file) => file,
            none => none.insert(temporary_file()?),
        };
        write_at(file, &self.tail, self.in_file)?;
        self.in_file += self.tail.len() as u64;
        if self.tail.capacity() > 4 * CHUNK {
            self.tail = Vec::new();
        }
        self.tail.clear();
        Ok(())
    }

    /// Moves the rest to the file, if there is one, because no rows will be added for a while.
    pub(crate) fn rest(&mut self) -> Result<()> {
        if self.file.is_some() && !self.tail.is_empty() {
            self.write()?;
        }
        self.tail.shrink_to_fit();
        Ok(())
    }

    /// The place in front of a row.
    pub fn place(&self, number: usize) -> Result<Place> {
        let mut place = Place::default();
        self.seek(&mut place, number)?;
        Ok(place)
    }

    /// Moves a place in front of a row. What has been read around it is kept.
    pub fn seek(&self, place: &mut Place, number: usize) -> Result<()> {
        let Some(mark) = self.marks.get(number / MARK).filter(|_| number < self.len) else {
            place.at = self.size();
            return Ok(());
        };
        place.at = *mark;
        for _ in 0..number % MARK {
            self.next_bytes(place)?;
        }
        Ok(())
    }

    /// The bytes of the next row, or `None` at the end.
    pub(crate) fn next_bytes<'a>(&'a self, place: &'a mut Place) -> Result<Option<&'a [u8]>> {
        if place.at >= self.size() {
            return Ok(None);
        }
        let len = u32::from_le_bytes(self.bytes(place, 4)?.try_into().map_err(|_| damaged())?) as usize;
        let row = self.bytes(place, 4 + len)?.len();
        place.at += row as u64;
        let start = place.at - len as u64;
        Ok(Some(match start.checked_sub(self.in_file) {
            Some(start) => &self.tail[start as usize..start as usize + len],
            None => &place.part[(start - place.from) as usize..][..len],
        }))
    }

    /// The next `count` bytes. A row lies either in the file or behind it.
    fn bytes<'a>(&'a self, place: &'a mut Place, count: usize) -> Result<&'a [u8]> {
        if let Some(start) = place.at.checked_sub(self.in_file) {
            return self.tail.get(start as usize..start as usize + count).ok_or_else(damaged);
        }
        let is_there = place.from <= place.at && place.at + count as u64 <= place.from + place.part.len() as u64;
        if !is_there {
            let file = self.file.as_ref().ok_or_else(damaged)?;
            let wanted = (count.max(CHUNK) as u64).min(self.in_file - place.at) as usize;
            place.part.resize(wanted, 0);
            let read = read_at(file, &mut place.part, place.at)?;
            place.part.truncate(read);
            place.from = place.at;
        }
        let start = (place.at - place.from) as usize;
        place.part.get(start..start + count).ok_or_else(damaged)
    }

    /// The next row, or `None` at the end.
    pub fn next(&self, place: &mut Place) -> Result<Option<Row>> {
        let mut row = Row::new();
        Ok(self.next_into(place, &mut row)?.then_some(row))
    }

    /// Reads the next row into memory that is used again. The result is false at the end.
    pub(crate) fn next_into(&self, place: &mut Place, row: &mut Row) -> Result<bool> {
        row.clear();
        let Some(bytes) = self.next_bytes(place)? else { return Ok(false) };
        let mut values = Values(bytes);
        while !values.0.is_empty() {
            row.push(values.value()?);
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(i: i64) -> Row {
        let long = "9".repeat(60) + "." + &i.unsigned_abs().to_string();
        vec![
            Value::Int64(i.wrapping_mul(0x1234_5678_9ABC_DEF1)),
            [Value::Null, Value::Bool(true), Value::Bool(false)][i as usize % 3].clone(),
            Value::Float64(i as f64 / 7.0),
            Value::Text("ğ".repeat(i as usize % 300)),
            Value::Decimal(if i % 2 == 0 { Decimal::parse_str(&long).unwrap() } else { Decimal::parse_str("-12.50").unwrap() }),
            Value::Timestamp(-i),
            Value::TimestampTz(i),
            Value::Interval(Interval { months: -1, days: i as i32, micros: i64::MIN }),
            Value::Blob(vec![i as u8; if i == 500 { 300_000 } else { 3 }]),
            Value::Jsonb(vec![1, 2]),
            Value::Array(vec![]),
            Value::Date(i32::MIN),
            Value::Time(i),
            Value::Uuid([i as u8; 16]),
        ]
    }

    #[test]
    fn rows_come_back_from_memory_and_from_the_file() {
        for limit in [0, 1000, 200_000, usize::MAX] {
            let mut store = RowStore::new(limit);
            assert!(store.next(&mut Place::default()).unwrap().is_none());
            for i in 0..1000 {
                store.push(row(i).iter()).unwrap();
            }
            assert_eq!(store.file.is_some(), limit != usize::MAX);
            for rested in [false, true] {
                let mut place = Place::default();
                for i in 0..1000 {
                    assert_eq!(format!("{:?}", store.next(&mut place).unwrap().unwrap()), format!("{:?}", row(i)), "{limit} {i}");
                }
                assert!(store.next(&mut place).unwrap().is_none());
                for i in [0, 1, 63, 64, 500, 501, 999] {
                    let found = store.next(&mut store.place(i).unwrap()).unwrap().unwrap();
                    assert_eq!(format!("{found:?}"), format!("{:?}", row(i as i64)));
                }
                assert!(store.next(&mut store.place(1000).unwrap()).unwrap().is_none());
                if !rested {
                    store.rest().unwrap();
                }
            }
        }
    }

    #[test]
    fn extreme_numbers() {
        for n in [0, -1, 1, 63, 64, -64, -65, i64::MAX, i64::MIN] {
            let mut bytes = vec![];
            push_row([Value::Int64(n)].iter(), &mut bytes);
            assert_eq!(Values(&bytes).value().unwrap(), Value::Int64(n));
            assert!(Values(&bytes[..bytes.len() - 1]).value().is_err());
        }
    }
}
