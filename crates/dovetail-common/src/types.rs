use std::fmt;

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
    Timestamp = 4, // microseconds since Unix epoch (i64)
    Text = 5,
    Blob = 6,
    Jsonb = 7, // Dovetail JSON Binary (DJB)
}

impl DataType {
    /// Returns the fixed byte width if this type is fixed-size, or None if variable-length.
    #[inline]
    pub const fn fixed_size(self) -> Option<usize> {
        match self {
            DataType::Bool => Some(1),
            DataType::Int64 | DataType::Float64 | DataType::Timestamp => Some(8),
            DataType::Text | DataType::Blob | DataType::Jsonb => None,
        }
    }

    #[inline]
    pub const fn alignment(self) -> usize {
        match self {
            DataType::Bool => 1,
            DataType::Int64 | DataType::Float64 | DataType::Timestamp => 8,
            DataType::Text | DataType::Blob | DataType::Jsonb => 8,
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
            4 => Some(DataType::Timestamp),
            5 => Some(DataType::Text),
            6 => Some(DataType::Blob),
            7 => Some(DataType::Jsonb),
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
            DataType::Timestamp => write!(f, "TIMESTAMP"),
            DataType::Text => write!(f, "TEXT"),
            DataType::Blob => write!(f, "BLOB"),
            DataType::Jsonb => write!(f, "JSONB"),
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
    Timestamp(i64),
    Text(String),
    Blob(Vec<u8>),
    Jsonb(Vec<u8>),
}

impl Value {
    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Bool(_) => Some(DataType::Bool),
            Value::Int64(_) => Some(DataType::Int64),
            Value::Float64(_) => Some(DataType::Float64),
            Value::Timestamp(_) => Some(DataType::Timestamp),
            Value::Text(_) => Some(DataType::Text),
            Value::Blob(_) => Some(DataType::Blob),
            Value::Jsonb(_) => Some(DataType::Jsonb),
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
            Value::Text(s) => ValueRef::Text(s.as_str()),
            Value::Blob(b) => ValueRef::Blob(b.as_slice()),
            Value::Jsonb(b) => ValueRef::Jsonb(b.as_slice()),
        }
    }
}

/// Zero-copy borrowed value reference directly pointing into a slotted page / row buffer.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ValueRef<'a> {
    Null,
    Bool(bool),
    Int64(i64),
    Float64(f64),
    Timestamp(i64),
    Text(&'a str),
    Blob(&'a [u8]),
    Jsonb(&'a [u8]),
}

impl<'a> ValueRef<'a> {
    pub fn to_owned(self) -> Value {
        match self {
            ValueRef::Null => Value::Null,
            ValueRef::Bool(v) => Value::Bool(v),
            ValueRef::Int64(v) => Value::Int64(v),
            ValueRef::Float64(v) => Value::Float64(v),
            ValueRef::Timestamp(v) => Value::Timestamp(v),
            ValueRef::Text(s) => Value::Text(s.to_owned()),
            ValueRef::Blob(b) => Value::Blob(b.to_vec()),
            ValueRef::Jsonb(b) => Value::Jsonb(b.to_vec()),
        }
    }
}
