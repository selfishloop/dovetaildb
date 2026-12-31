use std::fmt;

use crate::datetime::Interval;
use crate::decimal::Decimal;

pub type PageId = u32;
pub type Lsn = u64;
pub type TxnId = u64;
pub type TableId = u32;
pub type ColumnId = u16;

pub const INVALID_PAGE_ID: PageId = 0;
pub const INVALID_LSN: Lsn = 0;
pub const TXN_HEADER_SIZE: usize = 16; // xmin (u64) + xmax (u64)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DataType {
    Bool = 1,
    Int64 = 2,
    Float64 = 3,
    /// Seconds since 1970. Only tables from before version 0.3 have it, in place of `Timestamp`.
    TimestampSecs = 4,
    Text = 5,
    Blob = 6,
    Jsonb = 7,   // Dovetail JSON Binary (DJB)
    Decimal = 8, // 16 bytes in place; longer numbers are at the end of the row
    Date = 9,    // 4-byte fixed days since 1970-01-01 (i32)
    Time = 10,   // 8-byte fixed microseconds since midnight (i64)
    Uuid = 11,        // 16-byte fixed RFC 4122 UUID
    Array = 12,       // Varlen compact DJB binary array
    /// Like `TimestampSecs`, in place of `TimestampTz`.
    TimestampTzSecs = 13,
    Timestamp = 14,   // microseconds since 1970-01-01 00:00:00 (i64)
    TimestampTz = 15, // microseconds since 1970-01-01 00:00:00 UTC (i64)
    Interval = 16,    // microseconds (i64), days (i32), months (i32)
}

impl DataType {
    /// Returns the fixed byte width if this type is fixed-size, or None if variable-length.
    #[inline]
    pub const fn fixed_size(self) -> Option<usize> {
        match self {
            DataType::Bool => Some(1),
            DataType::Date => Some(4),
            DataType::Int64
            | DataType::Float64
            | DataType::TimestampSecs
            | DataType::TimestampTzSecs
            | DataType::Timestamp
            | DataType::TimestampTz
            | DataType::Time => Some(8),
            DataType::Decimal | DataType::Uuid | DataType::Interval => Some(16),
            DataType::Text | DataType::Blob | DataType::Jsonb | DataType::Array => None,
        }
    }

    #[inline]
    pub const fn alignment(self) -> usize {
        match self {
            DataType::Bool => 1,
            DataType::Date => 4,
            _ => 8,
        }
    }

    #[inline]
    pub const fn is_varlen(self) -> bool {
        self.fixed_size().is_none()
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(DataType::Bool),
            2 => Some(DataType::Int64),
            3 => Some(DataType::Float64),
            4 => Some(DataType::TimestampSecs),
            5 => Some(DataType::Text),
            6 => Some(DataType::Blob),
            7 => Some(DataType::Jsonb),
            8 => Some(DataType::Decimal),
            9 => Some(DataType::Date),
            10 => Some(DataType::Time),
            11 => Some(DataType::Uuid),
            12 => Some(DataType::Array),
            13 => Some(DataType::TimestampTzSecs),
            14 => Some(DataType::Timestamp),
            15 => Some(DataType::TimestampTz),
            16 => Some(DataType::Interval),
            _ => None,
        }
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DataType::Bool => write!(f, "BOOL"),
            DataType::Int64 => write!(f, "BIGINT"),
            DataType::Float64 => write!(f, "DOUBLE"),
            DataType::Timestamp | DataType::TimestampSecs => write!(f, "TIMESTAMP"),
            DataType::TimestampTz | DataType::TimestampTzSecs => write!(f, "TIMESTAMPTZ"),
            DataType::Interval => write!(f, "INTERVAL"),
            DataType::Text => write!(f, "TEXT"),
            DataType::Blob => write!(f, "BLOB"),
            DataType::Jsonb => write!(f, "JSONB"),
            DataType::Decimal => write!(f, "DECIMAL"),
            DataType::Date => write!(f, "DATE"),
            DataType::Time => write!(f, "TIME"),
            DataType::Uuid => write!(f, "UUID"),
            DataType::Array => write!(f, "ARRAY"),
        }
    }
}

/// Owned dynamic value (used for API inputs/outputs and non-vectorized fast paths).
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int64(i64),
    Float64(f64),
    /// Microseconds since 1970-01-01 00:00:00
    Timestamp(i64),
    /// Microseconds since 1970-01-01 00:00:00 UTC
    TimestampTz(i64),
    Interval(Interval),
    Text(String),
    Blob(Vec<u8>),
    Jsonb(Vec<u8>),
    Decimal(Decimal),
    Date(i32),
    Time(i64),
    Uuid([u8; 16]),
    Array(Vec<u8>),
}

// Rows are kept as values, so that a larger one costs memory everywhere.
const _: () = assert!(size_of::<Value>() == 32 && size_of::<Option<Value>>() == 32);

impl Value {
    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Bool(_) => Some(DataType::Bool),
            Value::Int64(_) => Some(DataType::Int64),
            Value::Float64(_) => Some(DataType::Float64),
            Value::Timestamp(_) => Some(DataType::Timestamp),
            Value::TimestampTz(_) => Some(DataType::TimestampTz),
            Value::Interval(_) => Some(DataType::Interval),
            Value::Text(_) => Some(DataType::Text),
            Value::Blob(_) => Some(DataType::Blob),
            Value::Jsonb(_) => Some(DataType::Jsonb),
            Value::Decimal(_) => Some(DataType::Decimal),
            Value::Date(_) => Some(DataType::Date),
            Value::Time(_) => Some(DataType::Time),
            Value::Uuid(_) => Some(DataType::Uuid),
            Value::Array(_) => Some(DataType::Array),
        }
    }

    #[inline]
    pub fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Value::Null => ValueRef::Null,
            Value::Bool(v) => ValueRef::Bool(*v),
            Value::Int64(v) => ValueRef::Int64(*v),
            Value::Float64(v) => ValueRef::Float64(*v),
            Value::Timestamp(v) => ValueRef::Timestamp(*v),
            Value::TimestampTz(v) => ValueRef::TimestampTz(*v),
            Value::Interval(v) => ValueRef::Interval(*v),
            Value::Text(s) => ValueRef::Text(s.as_str()),
            Value::Blob(b) => ValueRef::Blob(b.as_slice()),
            Value::Jsonb(b) => ValueRef::Jsonb(b.as_slice()),
            Value::Decimal(d) => ValueRef::Decimal(d.clone()),
            Value::Date(d) => ValueRef::Date(*d),
            Value::Time(t) => ValueRef::Time(*t),
            Value::Uuid(u) => ValueRef::Uuid(*u),
            Value::Array(b) => ValueRef::Array(b.as_slice()),
        }
    }
}

/// Zero-copy borrowed value reference directly pointing into a slotted page / row buffer.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueRef<'a> {
    Null,
    Bool(bool),
    Int64(i64),
    Float64(f64),
    Timestamp(i64),
    TimestampTz(i64),
    Interval(Interval),
    Text(&'a str),
    Blob(&'a [u8]),
    Jsonb(&'a [u8]),
    Decimal(Decimal),
    Date(i32),
    Time(i64),
    Uuid([u8; 16]),
    Array(&'a [u8]),
}

impl<'a> ValueRef<'a> {
    pub fn to_owned(self) -> Value {
        match self {
            ValueRef::Null => Value::Null,
            ValueRef::Bool(v) => Value::Bool(v),
            ValueRef::Int64(v) => Value::Int64(v),
            ValueRef::Float64(v) => Value::Float64(v),
            ValueRef::Timestamp(v) => Value::Timestamp(v),
            ValueRef::TimestampTz(v) => Value::TimestampTz(v),
            ValueRef::Interval(v) => Value::Interval(v),
            ValueRef::Text(s) => Value::Text(s.to_owned()),
            ValueRef::Blob(b) => Value::Blob(b.to_vec()),
            ValueRef::Jsonb(b) => Value::Jsonb(b.to_vec()),
            ValueRef::Decimal(d) => Value::Decimal(d),
            ValueRef::Date(d) => Value::Date(d),
            ValueRef::Time(t) => Value::Time(t),
            ValueRef::Uuid(u) => Value::Uuid(u),
            ValueRef::Array(b) => Value::Array(b.to_vec()),
        }
    }
}
