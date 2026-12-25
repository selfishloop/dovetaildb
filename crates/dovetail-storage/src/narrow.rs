//! The body of narrow rows (`ROW_FLAG_NARROW`): every number has only as many bytes as it needs.
//!
//! After the header with the transactions and the bitmap of NULLs, if there is one:
//! - 2 bits for each integer and float, then 2 bits for each NUMERIC: the size, see [`NUMBER`] and [`DECIMAL`]
//! - the columns whose size is always the same
//! - the integers and floats, then the NUMERICs
//! - where each column of variable length ends, except for the last one, which ends with the row
//! - the columns of variable length
//!
//! NULL has no bytes in the last part and the smallest size among the numbers.

use dovetail_common::{Decimal, DataType, DovetailError, NarrowPlace, Result, TableSchema, Value};

use crate::row::{ROW_FLAG_HAS_NULLS, ROW_FLAG_LARGE_VARLEN, ROW_FLAG_NARROW};

/// Bytes of an integer or a float. The smaller sizes hold a whole number; 4 bytes of a float are an `f32`.
/// Nothing is below 2, so that small counters do not outgrow their place when they change.
const NUMBER: [usize; 4] = [2, 3, 4, 8];
/// Bytes of a NUMERIC: the scale and the digits as a whole number.
const DECIMAL: [usize; 4] = [3, 5, 9, 16];

/// The bytes of four numbers for each value of the byte with their sizes.
const fn sums(sizes: [usize; 4]) -> [u8; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = (sizes[i & 3] + sizes[i >> 2 & 3] + sizes[i >> 4 & 3] + sizes[i >> 6]) as u8;
        i += 1;
    }
    table
}

static NUMBER_SUMS: [u8; 256] = sums(NUMBER);
static DECIMAL_SUMS: [u8; 256] = sums(DECIMAL);

/// For each value of a byte with sizes, where the numbers begin, seen from the first one.
static NUMBER_STARTS: [[u8; 4]; 256] = {
    let mut table = [[0; 4]; 256];
    let mut i = 0;
    while i < 256 {
        let first = NUMBER[i & 3] as u8;
        let second = first + NUMBER[i >> 2 & 3] as u8;
        table[i] = [0, first, second, second + NUMBER[i >> 4 & 3] as u8];
        i += 1;
    }
    table
};

/// The bytes of the first `n` numbers.
#[inline]
fn sum(table: &[u8; 256], smallest: usize, sizes: &[u8], n: usize) -> usize {
    let mut total = 0;
    if n >= 4 {
        for byte in &sizes[..n / 4] {
            total += table[*byte as usize] as usize;
        }
    }
    let rest = n % 4;
    if rest != 0 {
        let byte = sizes[n / 4] & ((1 << (2 * rest)) - 1);
        total += table[byte as usize] as usize - (4 - rest) * smallest;
    }
    total
}

#[inline]
fn size_code(sizes: &[u8], n: usize) -> usize {
    (sizes[n / 4] >> (2 * (n % 4)) & 3) as usize
}

fn code_of_int(v: i64) -> usize {
    match v {
        -0x8000..=0x7FFF => 0,
        -0x80_0000..=0x7F_FFFF => 1,
        -0x8000_0000..=0x7FFF_FFFF => 2,
        _ => 3,
    }
}

fn code_of_float(v: f64) -> usize {
    let whole = v as i32;
    // Compared as bits: -0.0 is not 0.
    if (whole as f64).to_bits() == v.to_bits() && code_of_int(whole as i64) < 2 {
        return code_of_int(whole as i64);
    }
    if v.is_finite() && ((v as f32) as f64).to_bits() == v.to_bits() { 2 } else { 3 }
}

fn code_of_decimal(bytes: &[u8; 16]) -> usize {
    let low = i64::from_le_bytes(bytes[1..9].try_into().unwrap());
    let sign = if low < 0 { 0xFF } else { 0 };
    if !Decimal::is_number_16(bytes) || bytes[9..].iter().any(|b| *b != sign) {
        return 3;
    }
    match low {
        -0x8000..=0x7FFF => 0,
        -0x8000_0000..=0x7FFF_FFFF => 1,
        _ => 2,
    }
}

/// Writes the part of a row behind the transactions to `out`, and the flags to its first byte. Returns
/// false if the row does not fit into this form; then `out` has something useless at its end.
pub(crate) fn encode(schema: &TableSchema, values: &[Value], out: &mut Vec<u8>) -> Result<bool> {
    let start = out.len();
    let has_nulls = values.iter().any(|v| matches!(v, Value::Null));
    let sizes_at = start + if has_nulls { schema.null_bitmap_len } else { 0 };
    let decimal_sizes_at = sizes_at + schema.number_count.div_ceil(4);
    let fixed_at = decimal_sizes_at + schema.decimal_count.div_ceil(4);
    let numbers_at = fixed_at + schema.narrow_fixed_len;
    out.resize(numbers_at, 0);

    let (mut numbers, mut decimals, mut bytes) = (0, 0, 0);
    for (i, value) in values.iter().enumerate() {
        let data_type = schema.layouts[i].data_type;
        let code = match (value, data_type) {
            (Value::Null, _) => {
                if !schema.layouts[i].nullable {
                    let name = &schema.columns[i].name;
                    return Err(DovetailError::InvalidArgument(format!("NULL value not allowed in NOT NULL column '{name}'")));
                }
                out[start + i / 8] |= 1 << (i % 8);
                0
            }
            (Value::Int64(v), DataType::Int64) => code_of_int(*v),
            (Value::Float64(v), DataType::Float64) => code_of_float(*v),
            (Value::Decimal(v), DataType::Decimal) => match v.to_bytes_16() {
                Some(bytes) => code_of_decimal(&bytes),
                None => return Ok(false),
            },
            (Value::Text(v), DataType::Text) => {
                bytes += v.len();
                0
            }
            (Value::Blob(v), DataType::Blob) | (Value::Jsonb(v), DataType::Jsonb) | (Value::Array(v), DataType::Array) => {
                bytes += v.len();
                0
            }
            (Value::Bool(_), DataType::Bool)
            | (Value::Timestamp(_), DataType::Timestamp | DataType::TimestampSecs)
            | (Value::TimestampTz(_), DataType::TimestampTz | DataType::TimestampTzSecs)
            | (Value::Interval(_), DataType::Interval)
            | (Value::Date(_), DataType::Date)
            | (Value::Time(_), DataType::Time)
            | (Value::Uuid(_), DataType::Uuid) => 0,
            (actual, expected) => {
                let actual = format!("{:?}", actual.data_type());
                return Err(DovetailError::TypeMismatch { expected: expected.to_string(), actual });
            }
        };
        match schema.narrow[i] {
            NarrowPlace::Number(n) => {
                out[sizes_at + n / 4] |= (code as u8) << (2 * (n % 4));
                numbers += NUMBER[code];
            }
            NarrowPlace::Decimal(n) => {
                out[decimal_sizes_at + n / 4] |= (code as u8) << (2 * (n % 4));
                decimals += DECIMAL[code];
            }
            _ => {}
        }
    }
    if bytes > u16::MAX as usize {
        return Ok(false);
    }
    let end_size = if bytes > u8::MAX as usize { 2 } else { 1 };
    let ends_at = numbers_at + numbers + decimals;
    let bytes_at = ends_at + schema.varlen_count.saturating_sub(1) * end_size;
    out.reserve(bytes_at + bytes - numbers_at);
    out.resize(bytes_at, 0);

    let (mut number_at, mut decimal_at) = (numbers_at, numbers_at + numbers);
    for (i, value) in values.iter().enumerate() {
        match schema.narrow[i] {
            NarrowPlace::Number(n) => {
                let code = size_code(&out[sizes_at..], n);
                let raw = match value {
                    Value::Int64(v) => v.to_le_bytes(),
                    Value::Float64(v) if code == 3 => v.to_le_bytes(),
                    Value::Float64(v) if code == 2 => ((*v as f32).to_bits() as u64).to_le_bytes(),
                    Value::Float64(v) => (*v as i64).to_le_bytes(),
                    _ => [0; 8],
                };
                // A copy whose length is not known would be a call.
                let to = &mut out[number_at..number_at + NUMBER[code]];
                match code {
                    0 => to.copy_from_slice(&raw[..2]),
                    1 => to.copy_from_slice(&raw[..3]),
                    2 => to.copy_from_slice(&raw[..4]),
                    _ => to.copy_from_slice(&raw),
                }
                number_at += NUMBER[code];
            }
            NarrowPlace::Decimal(n) => {
                let size = DECIMAL[size_code(&out[decimal_sizes_at..], n)];
                if let Value::Decimal(v) = value {
                    let raw = v.to_bytes_16().unwrap_or_default();
                    out[decimal_at..decimal_at + size].copy_from_slice(&raw[..size]);
                }
                decimal_at += size;
            }
            NarrowPlace::Varlen(n) => {
                match value {
                    Value::Text(v) => out.extend_from_slice(v.as_bytes()),
                    Value::Blob(v) | Value::Jsonb(v) | Value::Array(v) => out.extend_from_slice(v),
                    _ => {}
                }
                if n + 1 < schema.varlen_count {
                    let end = ((out.len() - bytes_at) as u16).to_le_bytes();
                    let at = ends_at + n * end_size;
                    out[at..at + end_size].copy_from_slice(&end[..end_size]);
                }
            }
            NarrowPlace::Fixed(offset) => {
                let at = fixed_at + offset;
                let mut put = |bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
                match value {
                    Value::Bool(v) => put(&[*v as u8]),
                    Value::Timestamp(v) | Value::TimestampTz(v) => {
                        let is_secs = matches!(schema.layouts[i].data_type, DataType::TimestampSecs | DataType::TimestampTzSecs);
                        put(&if is_secs { v.div_euclid(1_000_000) } else { *v }.to_le_bytes())
                    }
                    Value::Interval(v) => put(&v.to_bytes()),
                    Value::Date(v) => put(&v.to_le_bytes()),
                    Value::Time(v) => put(&v.to_le_bytes()),
                    Value::Uuid(v) => put(v),
                    _ => {}
                }
            }
        }
    }
    let nulls = if has_nulls { ROW_FLAG_HAS_NULLS } else { 0 };
    out[0] |= ROW_FLAG_NARROW | nulls | if end_size == 2 { ROW_FLAG_LARGE_VARLEN } else { 0 };
    Ok(true)
}

/// Writes `value` over the number `n` of a row. Returns false if it needs another size.
pub(crate) fn replace_number(row: &mut [u8], schema: &TableSchema, sizes_at: usize, n: usize, value: &Value) -> bool {
    let (code, raw) = match value {
        Value::Int64(v) => (code_of_int(*v), v.to_le_bytes()),
        Value::Float64(v) => match code_of_float(*v) {
            3 => (3, v.to_le_bytes()),
            2 => (2, ((*v as f32).to_bits() as u64).to_le_bytes()),
            code => (code, (*v as i64).to_le_bytes()),
        },
        _ => return false,
    };
    if size_code(&row[sizes_at..], n) != code {
        return false;
    }
    let at = sizes_at + schema.narrow_numbers_at + sum(&NUMBER_SUMS, NUMBER[0], &row[sizes_at..], n);
    let to = &mut row[at..at + NUMBER[code]];
    match code {
        0 => to.copy_from_slice(&raw[..2]),
        1 => to.copy_from_slice(&raw[..3]),
        2 => to.copy_from_slice(&raw[..4]),
        _ => to.copy_from_slice(&raw),
    }
    true
}

/// Where the numbers and what follows them begin in a narrow row.
#[derive(Clone, Copy, Default)]
pub(crate) struct Parts {
    numbers: u32,
    decimals: u32,
    /// The ends of the columns of variable length, and their size.
    ends: u32,
    end_size: u32,
}

impl Parts {
    /// `at` is where the row goes on after the bitmap of NULLs.
    #[inline(always)]
    pub fn new(data: &[u8], schema: &TableSchema, at: usize) -> Result<Self> {
        let numbers = at + schema.narrow_numbers_at;
        if data.len() < numbers {
            return Err(too_short(data.len()));
        }
        let decimals = numbers + sum(&NUMBER_SUMS, NUMBER[0], &data[at..], schema.number_count);
        let ends = if schema.decimal_count == 0 { decimals } else { decimals + all_decimals(data, schema, at) };
        let end_size = 1 + (data[0] & ROW_FLAG_LARGE_VARLEN) as usize;
        if data.len() < ends + schema.varlen_count.saturating_sub(1) * end_size {
            return Err(too_short(data.len()));
        }
        Ok(Self { numbers: numbers as u32, decimals: decimals as u32, ends: ends as u32, end_size: end_size as u32 })
    }

    /// Where the columns whose size is always the same begin.
    #[inline]
    pub fn fixed(&self, schema: &TableSchema) -> usize {
        self.numbers as usize - schema.narrow_fixed_len
    }

    /// The size and the place of a number. `at` is that of [`Parts::new`].
    #[inline(always)]
    fn number(&self, data: &[u8], at: usize, n: usize) -> (usize, usize) {
        let mut start = self.numbers as usize;
        if n >= 4 {
            start += sum(&NUMBER_SUMS, NUMBER[0], &data[at..], n & !3);
        }
        let sizes = data[at + n / 4];
        let i = n % 4;
        ((sizes >> (2 * i) & 3) as usize, start + NUMBER_STARTS[sizes as usize][i] as usize)
    }

    #[inline(always)]
    pub fn int(&self, data: &[u8], at: usize, n: usize) -> i64 {
        let (code, start) = self.number(data, at, n);
        whole(data, start, code)
    }

    #[inline]
    pub fn float(&self, data: &[u8], at: usize, n: usize) -> f64 {
        let (code, start) = self.number(data, at, n);
        match code {
            3 => f64::from_le_bytes(data[start..start + 8].try_into().unwrap()),
            2 => f32::from_le_bytes(data[start..start + 4].try_into().unwrap()) as f64,
            _ => whole(data, start, code) as f64,
        }
    }

    pub fn decimal(&self, data: &[u8], sizes_at: usize, n: usize) -> Decimal {
        let sizes = &data[sizes_at..];
        let at = self.decimals as usize + sum(&DECIMAL_SUMS, DECIMAL[0], sizes, n);
        let raw = &data[at..at + DECIMAL[size_code(sizes, n)]];
        let is_negative = raw.len() < 16 && raw[raw.len() - 1] & 0x80 != 0;
        let mut bytes = [if is_negative { 0xFF } else { 0 }; 16];
        bytes[..raw.len()].copy_from_slice(raw);
        Decimal::from_bytes_16(&bytes)
    }

    #[inline]
    pub fn varlen<'a>(&self, data: &'a [u8], n: usize, count: usize) -> &'a [u8] {
        let (ends, end_size) = (self.ends as usize, self.end_size as usize);
        let bytes = ends + (count - 1) * end_size;
        let end = |n: usize| {
            let at = ends + n * end_size;
            bytes + if end_size == 1 { data[at] as usize } else { u16::from_le_bytes([data[at], data[at + 1]]) as usize }
        };
        let start = if n == 0 { bytes } else { end(n - 1) };
        &data[start..if n + 1 == count { data.len() } else { end(n) }]
    }
}

#[inline(never)]
fn all_decimals(data: &[u8], schema: &TableSchema, at: usize) -> usize {
    sum(&DECIMAL_SUMS, DECIMAL[0], &data[at + schema.narrow_decimal_sizes_at..], schema.decimal_count)
}

#[cold]
fn too_short(len: usize) -> DovetailError {
    DovetailError::Corruption(format!("Row buffer too small: {len}"))
}

/// A whole number whose size has this code.
#[inline]
fn whole(data: &[u8], at: usize, code: usize) -> i64 {
    if let Some(bytes) = data.get(at..at + 8) {
        let unused = 64 - 8 * NUMBER[code] as u32;
        return i64::from_le_bytes(bytes.try_into().unwrap()) << unused >> unused;
    }
    match code {
        0 => i16::from_le_bytes([data[at], data[at + 1]]) as i64,
        1 => (i32::from_le_bytes([0, data[at], data[at + 1], data[at + 2]]) >> 8) as i64,
        2 => i32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as i64,
        _ => i64::from_le_bytes(data[at..at + 8].try_into().unwrap()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::{encode_wide, encode_row, rewrite_row_mvcc, row_xmin_xmax, RowView};
    use dovetail_common::{ColumnDef, Interval, ValueRef};

    fn values_of(data_type: DataType) -> Vec<Value> {
        let ints = [0, 1, -1, 0x7FFF, 0x8000, -0x8000, -0x8001, 0x7F_FFFF, 0x80_0000, -0x80_0000, -0x80_0001, 0x7FFF_FFFF];
        let ints = ints.into_iter().chain([0x8000_0000, -0x8000_0000, -0x8000_0001, i64::MAX, i64::MIN]);
        match data_type {
            DataType::Int64 => ints.map(Value::Int64).collect(),
            DataType::Float64 => ints
                .map(|v| v as f64)
                .chain([-0.0, 0.5, 499.5, 0.1, 1e300, f32::MAX as f64, f64::MIN_POSITIVE, f64::NAN, f64::INFINITY, f64::NEG_INFINITY])
                .map(Value::Float64)
                .collect(),
            DataType::Decimal => ["0", "1.50", "-1.50", "327.67", "327.68", "-32768", "21474836.47", "21474836.48", "-92233720368547758.08",
                "92233720368547758.08", "-1e30", "1e-20", "NaN", "Infinity", "-Infinity", "1e60", "-0.00"]
                .iter()
                .map(|v| Value::Decimal(Decimal::parse_str(v).unwrap()))
                .collect(),
            DataType::Text => [0, 1, 5, 255, 256, 70_000].iter().map(|n| Value::Text("é".repeat(n / 2) + &"x".repeat(n % 2))).collect(),
            DataType::Blob => vec![Value::Blob(vec![]), Value::Blob(vec![0, 255])],
            DataType::Jsonb => vec![Value::Jsonb(vec![1, 2, 3])],
            DataType::Array => vec![Value::Array(vec![9; 40])],
            DataType::Bool => vec![Value::Bool(true), Value::Bool(false)],
            DataType::Timestamp => vec![Value::Timestamp(i64::MIN), Value::Timestamp(-1)],
            DataType::TimestampTz => vec![Value::TimestampTz(i64::MAX), Value::TimestampTz(5)],
            DataType::TimestampSecs => vec![Value::Timestamp(-3_000_000)],
            DataType::TimestampTzSecs => vec![Value::TimestampTz(3_000_000)],
            DataType::Interval => vec![Value::Interval(Interval::from_bytes([7; 16]))],
            DataType::Date => vec![Value::Date(-5), Value::Date(i32::MAX)],
            DataType::Time => vec![Value::Time(86_399_999_999)],
            DataType::Uuid => vec![Value::Uuid([0xAB; 16])],
            #[allow(unreachable_patterns)]
            _ => vec![],
        }
    }

    /// Every bit counts: `-0.0`, NaN and the scale of a NUMERIC must stay as they are.
    fn same(a: &Value, b: &ValueRef) -> bool {
        match (a, b) {
            (Value::Float64(a), ValueRef::Float64(b)) => a.to_bits() == b.to_bits(),
            (a, b) => format!("{a:?}") == format!("{:?}", b.to_owned()),
        }
    }

    #[test]
    fn rows_come_back_as_they_were() {
        use DataType::*;
        let types = [Int64, Float64, Decimal, Text, Blob, Jsonb, Array, Bool, Timestamp, TimestampTz, TimestampSecs, TimestampTzSecs, Interval, Date, Time, Uuid];
        let mut seed = 11u64;
        let mut below = |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let (mut row, mut wide, mut changed) = (vec![], vec![], vec![]);
        let (mut narrow_rows, mut narrow_bytes, mut wide_bytes) = (0, 0, 0);
        for _ in 0..20_000 {
            let columns = (0..1 + below(14)).map(|i| ColumnDef::new(format!("c{i}"), types[below(types.len())], true));
            let schema = TableSchema::new(1, "t", columns.collect(), 0).unwrap();
            let values: Vec<Value> = schema.columns.iter().map(|c| {
                let mut all = values_of(c.data_type);
                if below(5) == 0 { Value::Null } else { all.swap_remove(below(all.len())) }
            }).collect();
            let xmin = [0, 7, u32::MAX as u64 + 5][below(3)];
            encode_row(&schema, xmin, 0, &values, &mut row).unwrap();
            encode_wide(&schema, xmin, 0, &values, &mut wide).unwrap();
            if row[0] & ROW_FLAG_NARROW != 0 {
                narrow_rows += 1;
                narrow_bytes += row.len();
                wide_bytes += wide.len();
            }
            for row in [&row, &wide] {
                for (new_xmin, new_xmax) in [(xmin, 0), (xmin, 9), (0, 0), (0, 9), (3, u32::MAX as u64 + 1), (0, u32::MAX as u64 + 1)] {
                    rewrite_row_mvcc(row, new_xmin, new_xmax, &mut changed);
                    assert_eq!(row_xmin_xmax(&changed), Some((new_xmin, new_xmax)));
                    let view = RowView::new(&changed, &schema).unwrap();
                    assert_eq!((view.xmin(), view.xmax()), (new_xmin, new_xmax));
                    for (i, value) in values.iter().enumerate() {
                        assert!(same(value, &view.get_value(i)), "{value:?} {:?}", view.get_value(i));
                        assert_eq!(view.is_null(i), matches!(value, Value::Null));
                        match value {
                            Value::Int64(v) => assert_eq!(view.get_i64(i), Some(*v)),
                            Value::Float64(v) => assert_eq!(view.get_f64(i).map(f64::to_bits), Some(v.to_bits())),
                            Value::Bool(v) => assert_eq!(view.get_bool(i), Some(*v)),
                            Value::Text(v) => assert!(view.get_str(i) == Some(v) && view.eq_str(i, v)),
                            _ => {}
                        }
                    }
                }
            }
        }
        assert!(narrow_rows > 10_000 && narrow_bytes < wide_bytes, "{narrow_rows} {narrow_bytes} {wide_bytes}");
    }

    #[test]
    fn deleting_a_row_that_all_see_does_not_make_it_longer() {
        let schema = TableSchema::new(1, "t", vec![ColumnDef::new("a", DataType::Int64, false)], 0).unwrap();
        let (mut row, mut deleted) = (vec![], vec![]);
        encode_row(&schema, 7, 0, &[Value::Int64(5)], &mut row).unwrap();
        rewrite_row_mvcc(&row, 0, 9, &mut deleted);
        assert_eq!(row.len(), deleted.len());
    }

    #[test]
    fn short_rows_are_an_error() {
        let columns = vec![ColumnDef::new("a", DataType::Int64, false), ColumnDef::new("b", DataType::Text, false), ColumnDef::new("c", DataType::Text, false)];
        let schema = TableSchema::new(1, "t", columns, 0).unwrap();
        let mut row = vec![];
        encode_row(&schema, 7, 0, &[Value::Int64(5), Value::Text(String::new()), Value::Text(String::new())], &mut row).unwrap();
        for len in 0..row.len() {
            assert!(RowView::new(&row[..len], &schema).is_err());
        }
        assert!(matches!(encode_row(&schema, 7, 0, &[Value::Bool(true), Value::Text(String::new()), Value::Null], &mut row), Err(DovetailError::TypeMismatch { .. })));
        assert!(encode_row(&schema, 7, 0, &[Value::Int64(1), Value::Null, Value::Null], &mut row).is_err());
    }
}
