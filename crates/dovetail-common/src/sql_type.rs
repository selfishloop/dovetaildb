use std::fmt;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::DataType;

/// The type of a column or an expression as SQL sees it. [`DataType`] says how values are stored,
/// which is the same for several SQL types: all integers are stored in 8 bytes, for example.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum SqlType {
    /// A quoted literal, NULL or parameter whose type the context has not decided yet.
    #[default]
    Unknown,
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    /// Precision and scale.
    Numeric(Option<(u16, i16)>),
    Text,
    Varchar(Option<u32>),
    Char(Option<u32>),
    Name,
    Bytea,
    Json,
    Jsonb,
    /// Kept as the text that PostgreSQL shows for a path.
    JsonPath,
    /// Both kept as the text that PostgreSQL shows.
    TsVector,
    TsQuery,
    Date,
    /// Digits after the decimal point of the seconds, 6 if not given.
    Time(Option<u8>),
    Timestamp(Option<u8>),
    TimestampTz(Option<u8>),
    Interval,
    Uuid,
    Oid,
    RegClass,
    RegType,
    RegProc,
    RegNamespace,
    RegRole,
    /// The number of a configuration for text search.
    RegConfig,
    /// PostgreSQL's type `"char"`, one byte. Its value is kept as the text that is shown for it.
    InternalChar,
    /// The number of a transaction.
    Xid,
    /// Only the system tables have it. The value is a text.
    NodeTree,
    AclItem,
    Array(Box<SqlType>),
    /// `int2vector` or `oidvector`: an array that counts from 0 and is shown as `1 2 3`.
    Vector(Box<SqlType>),
    /// A row with columns that have no names.
    Record,
    /// A row whose columns are known. The value is a text, as that of a `Record`.
    Row(Vec<(String, SqlType)>),
    Void,
    /// The value is the number of the label.
    Enum(Arc<EnumType>),
    /// A name that only the catalog knows, as a query has it.
    Named(String),
}

/// A type of `CREATE TYPE .. AS ENUM`.
#[derive(Debug, Clone)]
pub struct EnumType {
    pub oid: i32,
    pub array_oid: i32,
    /// With the schema, unless that is `public`.
    pub name: String,
    /// The name as SQL has it.
    pub shown: String,
    /// In their order, which is that of the numbers.
    pub labels: Vec<(i64, String)>,
}

/// Stored SQL texts have the number of such a type after this instead of its name, so that they stay right
/// when it gets another one.
pub const PINNED_TYPE: &str = "pg_type#";

/// The distance between the numbers of labels that are added at the end. Others go in between.
pub const LABEL_STEP: i64 = 1 << 32;

impl EnumType {
    pub fn label(&self, number: i64) -> Option<&str> {
        self.labels.binary_search_by_key(&number, |l| l.0).ok().map(|i| &self.labels[i].1[..])
    }

    pub fn number(&self, label: &str) -> Option<i64> {
        self.labels.iter().find(|l| l.1 == label).map(|l| l.0)
    }

    /// The name without the schema.
    pub fn short_name(&self) -> &str {
        self.name.split_once('.').map_or(&self.name, |(_, name)| name)
    }
}

// The same type after a change of its labels or its name.
impl PartialEq for EnumType {
    fn eq(&self, other: &EnumType) -> bool {
        self.oid == other.oid
    }
}

impl Eq for EnumType {}

impl Hash for EnumType {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.oid.hash(state)
    }
}

use SqlType::*;

/// Name, OID, OID of the array type, size (-1 if it varies).
const TYPES: &[(SqlType, &str, i32, i32, i16)] = &[
    (Bool, "boolean", 16, 1000, 1),
    (Bytea, "bytea", 17, 1001, -1),
    (InternalChar, "\"char\"", 18, 1002, 1),
    (Name, "name", 19, 1003, 64),
    (Int8, "bigint", 20, 1016, 8),
    (Int2, "smallint", 21, 1005, 2),
    (Int4, "integer", 23, 1007, 4),
    (RegProc, "regproc", 24, 1008, 4),
    (Text, "text", 25, 1009, -1),
    (Oid, "oid", 26, 1028, 4),
    (Xid, "xid", 28, 1011, 4),
    (Json, "json", 114, 199, -1),
    (NodeTree, "pg_node_tree", 194, 0, -1),
    (Float4, "real", 700, 1021, 4),
    (Float8, "double precision", 701, 1022, 8),
    (Unknown, "unknown", 705, 0, -2),
    (AclItem, "aclitem", 1033, 1034, 16),
    (Char(None), "character", 1042, 1014, -1),
    (Varchar(None), "character varying", 1043, 1015, -1),
    (Date, "date", 1082, 1182, 4),
    (Time(None), "time without time zone", 1083, 1183, 8),
    (Timestamp(None), "timestamp without time zone", 1114, 1115, 8),
    (TimestampTz(None), "timestamp with time zone", 1184, 1185, 8),
    (Interval, "interval", 1186, 1187, 16),
    (Numeric(None), "numeric", 1700, 1231, -1),
    (RegClass, "regclass", 2205, 2210, 4),
    (RegType, "regtype", 2206, 2211, 4),
    (Record, "record", 2249, 2287, -1),
    (Void, "void", 2278, 0, 4),
    (Uuid, "uuid", 2950, 2951, 16),
    (TsVector, "tsvector", 3614, 3643, -1),
    (TsQuery, "tsquery", 3615, 3645, -1),
    (RegConfig, "regconfig", 3734, 3735, 4),
    (Jsonb, "jsonb", 3802, 3807, -1),
    (JsonPath, "jsonpath", 4072, 4073, -1),
    (RegNamespace, "regnamespace", 4089, 4090, 4),
    (RegRole, "regrole", 4096, 4097, 4),
];

impl SqlType {
    /// If both are the same without length, precision and scale.
    pub fn has_base_of(&self, other: &SqlType) -> bool {
        match (self, other) {
            (Array(a), Array(b)) => a.has_base_of(b),
            (Numeric(_), Numeric(_)) | (Varchar(_), Varchar(_)) | (Char(_), Char(_)) | (Time(_), Time(_)) => true,
            (Timestamp(_), Timestamp(_)) | (TimestampTz(_), TimestampTz(_)) => true,
            (a, b) => a == b,
        }
    }

    /// The type without length, precision or scale.
    pub fn base(&self) -> SqlType {
        match self {
            Numeric(_) => Numeric(None),
            Varchar(_) => Varchar(None),
            Char(_) => Char(None),
            Time(_) => Time(None),
            Timestamp(_) => Timestamp(None),
            TimestampTz(_) => TimestampTz(None),
            Array(item) => Array(Box::new(item.base())),
            other => other.clone(),
        }
    }

    fn entry(&self) -> &'static (SqlType, &'static str, i32, i32, i16) {
        let base = if self.is_record() { Record } else { self.base() };
        TYPES.iter().find(|t| t.0 == base).unwrap_or_else(|| Text.entry())
    }

    pub fn oid(&self) -> i32 {
        match self {
            Array(item) => match &**item {
                Vector(item) => if **item == Int2 { 1006 } else { 1013 },
                Enum(ty) => ty.array_oid,
                item => item.entry().3,
            },
            Vector(item) => if **item == Int2 { 22 } else { 30 },
            Enum(ty) => ty.oid,
            _ => self.entry().2,
        }
    }

    /// Bytes of a value in the binary format, -1 if it varies.
    pub fn size(&self) -> i16 {
        match self {
            Array(_) | Vector(_) => -1,
            Enum(_) => 4,
            _ => self.entry().4,
        }
    }

    /// PostgreSQL's `atttypmod`, which holds the length or the precision, or -1.
    pub fn typmod(&self) -> i32 {
        match self {
            Numeric(Some((precision, scale))) => ((*precision as i32) << 16 | *scale as i32 & 0x7FF) + 4,
            Varchar(Some(n)) | Char(Some(n)) => *n as i32 + 4,
            Time(Some(n)) | Timestamp(Some(n)) | TimestampTz(Some(n)) => *n as i32,
            Array(item) => item.typmod(),
            _ => -1,
        }
    }

    pub fn from_oid(oid: i32, typmod: i32) -> Option<SqlType> {
        if let Some(t) = TYPES.iter().find(|t| t.2 == oid) {
            return Some(t.0.with_typmod(typmod));
        }
        let vector = |item: SqlType| Vector(Box::new(item));
        match oid {
            22 => return Some(vector(Int2)),
            30 => return Some(vector(Oid)),
            1006 => return Some(Array(Box::new(vector(Int2)))),
            1013 => return Some(Array(Box::new(vector(Oid)))),
            _ => {}
        }
        let item = TYPES.iter().find(|t| t.3 == oid && oid != 0)?;
        Some(Array(Box::new(item.0.with_typmod(typmod))))
    }

    fn with_typmod(&self, typmod: i32) -> SqlType {
        let length = u32::try_from(typmod - 4).ok();
        let digits = u8::try_from(typmod).ok();
        match self {
            Numeric(_) => Numeric(length.map(|n| ((n >> 16) as u16, ((n as i16) << 5) >> 5))),
            Varchar(_) => Varchar(length),
            Char(_) => Char(length),
            Time(_) => Time(digits),
            Timestamp(_) => Timestamp(digits),
            TimestampTz(_) => TimestampTz(digits),
            other => other.clone(),
        }
    }

    /// The type for a name of one word, such as `int4`. Arguments and `[]` are not part of the name.
    pub fn from_name(name: &str) -> Option<SqlType> {
        Some(match name.to_ascii_lowercase().as_str() {
            "bool" | "boolean" => Bool,
            "smallint" | "int2" => Int2,
            "int" | "integer" | "int4" => Int4,
            "bigint" | "int8" | "int64" => Int8,
            "real" | "float4" => Float4,
            "float" | "float8" | "double" => Float8,
            "numeric" | "decimal" | "dec" => Numeric(None),
            "text" | "string" => Text,
            "varchar" => Varchar(None),
            "char" | "character" | "bpchar" => Char(None),
            "name" => Name,
            "bytea" | "blob" | "binary" => Bytea,
            "json" => Json,
            "jsonb" => Jsonb,
            "jsonpath" => JsonPath,
            "tsvector" => TsVector,
            "tsquery" => TsQuery,
            "regconfig" => RegConfig,
            "date" => Date,
            "time" => Time(None),
            "timestamp" | "datetime" => Timestamp(None),
            "timestamptz" => TimestampTz(None),
            "interval" => Interval,
            "uuid" => Uuid,
            "oid" => Oid,
            "xid" => Xid,
            "regclass" => RegClass,
            "regtype" => RegType,
            "regproc" | "regprocedure" => RegProc,
            "regnamespace" => RegNamespace,
            "regrole" => RegRole,
            "int2vector" => Vector(Box::new(Int2)),
            "oidvector" => Vector(Box::new(Oid)),
            "record" => Record,
            "void" => Void,
            "unknown" => Unknown,
            "aclitem" => AclItem,
            "pg_node_tree" => NodeTree,
            _ => return None,
        })
    }

    /// The type of columns that were created before types were recorded.
    pub fn from_storage(data_type: DataType) -> SqlType {
        match data_type {
            DataType::Bool => Bool,
            DataType::Int64 => Int8,
            DataType::Float64 => Float8,
            DataType::Timestamp | DataType::TimestampSecs => Timestamp(None),
            DataType::TimestampTz | DataType::TimestampTzSecs => TimestampTz(None),
            DataType::Interval => Interval,
            DataType::Text => Text,
            DataType::Blob => Bytea,
            DataType::Jsonb => Jsonb,
            DataType::Decimal => Numeric(None),
            DataType::Date => Date,
            DataType::Time => Time(None),
            DataType::Uuid => Uuid,
            DataType::Array => Array(Box::new(Text)),
        }
    }

    pub fn storage(&self) -> DataType {
        match self {
            Bool => DataType::Bool,
            Int2 | Int4 | Int8 | Oid | RegClass | RegType | RegProc | RegNamespace | RegRole | RegConfig | Xid | Enum(_) => DataType::Int64,
            Float4 | Float8 => DataType::Float64,
            Numeric(_) => DataType::Decimal,
            // `json` keeps the text as it was written.
            Unknown | Text | Varchar(_) | Char(_) | Name | Json | JsonPath | Record | Row(_) | Void | Named(_) => DataType::Text,
            InternalChar | NodeTree | AclItem | TsVector | TsQuery => DataType::Text,
            Interval => DataType::Interval,
            Bytea => DataType::Blob,
            Jsonb => DataType::Jsonb,
            Date => DataType::Date,
            Time(_) => DataType::Time,
            Timestamp(_) => DataType::Timestamp,
            TimestampTz(_) => DataType::TimestampTz,
            Uuid => DataType::Uuid,
            Array(_) | Vector(_) => DataType::Array,
        }
    }

    pub fn is_integer(&self) -> bool {
        matches!(self, Int2 | Int4 | Int8)
    }

    pub fn is_float(&self) -> bool {
        matches!(self, Float4 | Float8)
    }

    pub fn is_number(&self) -> bool {
        self.is_integer() || self.is_float() || matches!(self, Numeric(_))
    }

    pub fn is_string(&self) -> bool {
        matches!(self, Text | Varchar(_) | Char(_) | Name)
    }

    /// `oid` and the types that show an OID as a name.
    pub fn is_oid(&self) -> bool {
        matches!(self, Oid | RegClass | RegType | RegProc | RegNamespace | RegRole | RegConfig)
    }

    pub fn is_date_time(&self) -> bool {
        matches!(self, Date | Timestamp(_) | TimestampTz(_))
    }

    pub fn is_record(&self) -> bool {
        matches!(self, Record | Row(_))
    }

    /// The type whose labels the values are, or the items of the array.
    pub fn enumeration(&self) -> Option<&Arc<EnumType>> {
        match self {
            Enum(ty) => Some(ty),
            Array(item) => item.enumeration(),
            _ => None,
        }
    }

    /// The type of the items of an array.
    pub fn item(&self) -> Option<&SqlType> {
        match self {
            Array(item) | Vector(item) => Some(item),
            _ => None,
        }
    }
}

/// The name as PostgreSQL's `format_type` gives it.
impl fmt::Display for SqlType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = self.entry().1;
        match self {
            Array(item) => write!(f, "{item}[]"),
            Vector(item) => f.write_str(if **item == Int2 { "int2vector" } else { "oidvector" }),
            Enum(ty) => f.write_str(&ty.shown),
            Named(name) if name.starts_with(PINNED_TYPE) => write!(f, "\"{name}\""),
            Named(name) => f.write_str(name),
            Numeric(Some((p, s))) => write!(f, "{name}({p},{s})"),
            Varchar(Some(n)) | Char(Some(n)) => write!(f, "{name}({n})"),
            // The precision comes before `with time zone`.
            Time(Some(n)) | Timestamp(Some(n)) | TimestampTz(Some(n)) => {
                let (word, zone) = name.split_once(' ').unwrap();
                write!(f, "{word}({n}) {zone}")
            }
            _ => f.write_str(name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oid_and_typmod_describe_the_type() {
        let types = [
            Numeric(Some((10, 2))),
            Varchar(Some(5)),
            Char(None),
            Timestamp(Some(3)),
            Array(Box::new(Int4)),
            Array(Box::new(Varchar(Some(7)))),
            Int2,
            InternalChar,
            Vector(Box::new(Oid)),
            Array(Box::new(Vector(Box::new(Int2)))),
        ];
        for ty in types {
            assert_eq!(SqlType::from_oid(ty.oid(), ty.typmod()), Some(ty));
        }
        assert_eq!(Timestamp(Some(3)).to_string(), "timestamp(3) without time zone");
        assert_eq!(Array(Box::new(Numeric(Some((4, 1))))).to_string(), "numeric(4,1)[]");
    }
}
