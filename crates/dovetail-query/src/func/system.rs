//! Functions that ask the database or the session, most of them by name through [`Env::system`].

use dovetail_common::datetime::MICROS_PER_SECOND;
use dovetail_common::{Decimal, DovetailError, Result, SqlType, Value};

use super::{hash, Args, Def};
use crate::array::Array;

fn text(s: impl Into<String>) -> Result<Value> {
    Ok(Value::Text(s.into()))
}

const SIZE_UNITS: [(&str, i128); 6] = [("bytes", 0), ("kB", 10), ("MB", 20), ("GB", 30), ("TB", 40), ("PB", 50)];

fn size_pretty(mut size: i128) -> String {
    // The number keeps one more bit from `kB` on, which decides how it is rounded.
    for (i, (unit, bits)) in SIZE_UNITS.iter().enumerate() {
        let limit = if i == 0 { 10 * 1024 } else { 20 * 1024 - 1 };
        if size.abs() < limit || i == SIZE_UNITS.len() - 1 {
            let shown = if i == 0 { size } else { (size + size.signum()) / 2 };
            return format!("{shown} {unit}");
        }
        size /= 1 << (SIZE_UNITS[i + 1].1 - bits - (i == 0) as i128);
    }
    String::new()
}

fn size_bytes(s: &str) -> Result<Value> {
    let error = || DovetailError::sql("22023", format!("invalid size: \"{s}\""));
    let trimmed = s.trim();
    let end = trimmed.find(|c: char| c.is_alphabetic() || c.is_whitespace()).unwrap_or(trimmed.len());
    let number = Decimal::parse_str(&trimmed[..end]).map_err(|_| error())?;
    let unit = trimmed[end..].trim();
    let bits = match unit {
        "" | "B" => 0,
        _ => SIZE_UNITS.iter().find(|(name, _)| name.eq_ignore_ascii_case(unit)).ok_or_else(error)?.1,
    };
    let bytes = number.checked_mul(&Decimal::from_i64(1 << bits))?;
    bytes.to_i64().map(Value::Int64).ok_or_else(|| DovetailError::sql("22003", "bigint out of range"))
}

/// A UUID that starts with the time in milliseconds.
fn uuid_v7(a: &Args) -> Value {
    let micros = a.env.unique_micros();
    let mut bytes = random_uuid(a, 7);
    bytes[..6].copy_from_slice(&((micros / 1000) as u64).to_be_bytes()[2..]);
    // The rest of the time follows, so that the values are in order within a millisecond.
    let fraction = ((micros % 1000) * 4096 / 1000) as u16;
    bytes[6] = 0x70 | (fraction >> 8) as u8;
    bytes[7] = fraction as u8;
    Value::Uuid(bytes)
}

fn random_uuid(a: &Args, version: u8) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes[..8].copy_from_slice(&a.env.secure_random_bits().to_le_bytes());
    bytes[8..].copy_from_slice(&a.env.secure_random_bits().to_le_bytes());
    bytes[6] = bytes[6] & 0x0f | version << 4;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    bytes
}

fn uuid(a: &Args) -> Result<[u8; 16]> {
    match *a.value(0) {
        Value::Uuid(u) => Ok(u),
        _ => Err(DovetailError::sql("XX000", "argument is not a uuid")),
    }
}

fn format_type(a: &Args) -> Result<Value> {
    if a.is_null(0) {
        return Ok(Value::Null);
    }
    let typmod = if a.is_null(1) { -1 } else { a.int(1)? as i32 };
    text(SqlType::from_oid(a.int(0)? as i32, typmod).map_or("???".into(), |t| t.to_string()))
}

fn column_size(value: &Value, ty: &SqlType) -> i64 {
    match value {
        // Short values have a header of one byte.
        Value::Text(s) => s.len() as i64 + if s.len() < 127 { 1 } else { 4 },
        Value::Blob(b) => b.len() as i64 + if b.len() < 127 { 1 } else { 4 },
        Value::Jsonb(b) | Value::Array(b) => b.len() as i64 + 4,
        Value::Decimal(d) => 3 + 2 * d.digits().len().div_ceil(4) as i64,
        _ => ty.size().max(1) as i64,
    }
}


/// `ask!("name")` gives a function that asks the database.
macro_rules! ask {
    ($name:literal) => {
        |a: &Args| a.env.system($name, &a.values.iter().map(|v| v.clone().into_owned()).collect::<Vec<_>>())
    };
}

pub const FUNCTIONS: &[Def] = &[
    ("!gen_random_uuid", "", "uuid", |a| Ok(Value::Uuid(random_uuid(a, 4)))),
    ("!uuidv4", "", "uuid", |a| Ok(Value::Uuid(random_uuid(a, 4)))),
    ("!uuidv7", "", "uuid", |a| Ok(uuid_v7(a))),
    ("uuid_extract_version", "uuid", "int2", |a| {
        let bytes = uuid(a)?;
        Ok(if bytes[8] & 0xc0 == 0x80 { Value::Int64((bytes[6] >> 4) as i64) } else { Value::Null })
    }),
    ("uuid_extract_timestamp", "uuid", "timestamptz", |a| {
        let bytes = uuid(a)?;
        if bytes[8] & 0xc0 != 0x80 || bytes[6] >> 4 != 7 {
            return Ok(Value::Null);
        }
        let millis = bytes[..6].iter().fold(0i64, |n, b| n << 8 | *b as i64);
        Ok(Value::TimestampTz(millis * (MICROS_PER_SECOND / 1000)))
    }),
    // Sequences
    ("!nextval", "regclass", "int8", ask!("nextval")),
    ("!currval", "regclass", "int8", ask!("currval")),
    ("!lastval", "", "int8", ask!("lastval")),
    ("!setval", "regclass,int8;regclass,int8,bool", "int8", ask!("setval")),
    ("~pg_get_serial_sequence", "text,text", "text", ask!("pg_get_serial_sequence")),
    // Session
    ("~version", "", "text", ask!("version")),
    ("?~current_setting", "text;text,bool", "text", ask!("current_setting")),
    ("?!set_config", "text,text,bool", "text", ask!("set_config")),
    ("~current_user", "", "name", ask!("current_user")),
    ("~session_user", "", "name", ask!("session_user")),
    ("~user", "", "name", ask!("current_user")),
    ("~current_role", "", "name", ask!("current_user")),
    ("~current_schema", "", "name", ask!("current_schema")),
    ("~current_schemas", "bool", "name[]", ask!("current_schemas")),
    ("~current_database", "", "name", ask!("current_database")),
    ("~current_catalog", "", "name", ask!("current_database")),
    ("~pg_backend_pid", "", "int4", ask!("pg_backend_pid")),
    ("~pg_postmaster_start_time", "", "timestamptz", ask!("pg_postmaster_start_time")),
    ("~pg_conf_load_time", "", "timestamptz", ask!("pg_postmaster_start_time")),
    ("~pg_is_in_recovery", "", "bool", |_| Ok(Value::Bool(false))),
    ("~inet_client_addr", "", "text", |_| Ok(Value::Null)),
    ("~inet_client_port", "", "int4", |_| Ok(Value::Null)),
    ("~inet_server_addr", "", "text", |_| Ok(Value::Null)),
    ("~inet_server_port", "", "int4", |_| Ok(Value::Null)),
    ("!pg_cancel_backend", "int4", "bool", ask!("pg_cancel_backend")),
    ("!pg_terminate_backend", "int4;int4,int8", "bool", ask!("pg_terminate_backend")),
    ("!pg_notify", "text,text", "void", ask!("pg_notify")),
    ("~txid_current", "", "int8", ask!("txid_current")),
    ("~pg_current_xact_id", "", "int8", ask!("txid_current")),
    // Locks that the program defines
    ("!pg_advisory_lock", "int8;int4,int4", "void", ask!("pg_advisory_lock")),
    ("!pg_advisory_xact_lock", "int8;int4,int4", "void", ask!("pg_advisory_xact_lock")),
    ("!pg_advisory_lock_shared", "int8;int4,int4", "void", ask!("pg_advisory_lock_shared")),
    ("!pg_advisory_xact_lock_shared", "int8;int4,int4", "void", ask!("pg_advisory_xact_lock_shared")),
    ("!pg_try_advisory_lock", "int8;int4,int4", "bool", ask!("pg_try_advisory_lock")),
    ("!pg_try_advisory_xact_lock", "int8;int4,int4", "bool", ask!("pg_try_advisory_xact_lock")),
    ("!pg_try_advisory_lock_shared", "int8;int4,int4", "bool", ask!("pg_try_advisory_lock_shared")),
    ("!pg_try_advisory_xact_lock_shared", "int8;int4,int4", "bool", ask!("pg_try_advisory_xact_lock_shared")),
    ("!pg_advisory_unlock", "int8;int4,int4", "bool", ask!("pg_advisory_unlock")),
    ("!pg_advisory_unlock_shared", "int8;int4,int4", "bool", ask!("pg_advisory_unlock_shared")),
    ("!pg_advisory_unlock_all", "", "void", ask!("pg_advisory_unlock_all")),
    // Sizes
    ("!pg_database_size", "name;oid", "int8", ask!("pg_database_size")),
    ("!pg_relation_size", "regclass;regclass,text", "int8", ask!("pg_relation_size")),
    ("!pg_table_size", "regclass", "int8", ask!("pg_table_size")),
    ("!pg_indexes_size", "regclass", "int8", ask!("pg_indexes_size")),
    ("!pg_total_relation_size", "regclass", "int8", ask!("pg_total_relation_size")),
    ("pg_size_pretty", "int8", "text", |a| text(size_pretty(a.int(0)? as i128))),
    ("pg_size_pretty", "numeric", "text", |a| {
        let size = a.decimal(0)?.trunc(0)?.to_string().parse();
        text(size_pretty(size.map_err(|_| DovetailError::sql("22003", "value overflows numeric format"))?))
    }),
    ("pg_size_bytes", "text", "int8", |a| size_bytes(a.text(0)?)),
    ("pg_column_size", "any", "int4", |a| Ok(Value::Int64(column_size(a.value(0), &a.types[0])))),
    // Definitions
    ("~pg_get_indexdef", "oid;oid,int4,bool", "text", ask!("pg_get_indexdef")),
    ("~pg_get_constraintdef", "oid;oid,bool", "text", ask!("pg_get_constraintdef")),
    ("~pg_get_viewdef", "text;oid;text,bool;oid,bool;oid,int4", "text", ask!("pg_get_viewdef")),
    ("~pg_get_triggerdef", "oid;oid,bool", "text", ask!("pg_get_triggerdef")),
    ("~pg_get_functiondef", "oid", "text", |_| Ok(Value::Null)),
    ("~pg_get_function_arguments", "oid", "text", |_| Ok(Value::Null)),
    ("~pg_get_function_identity_arguments", "oid", "text", |_| Ok(Value::Null)),
    ("~pg_get_function_result", "oid", "text", |_| Ok(Value::Null)),
    ("~pg_get_ruledef", "oid;oid,bool", "text", |_| Ok(Value::Null)),
    ("~pg_get_partkeydef", "oid", "text", |_| Ok(Value::Null)),
    ("~pg_get_statisticsobjdef", "oid", "text", |_| Ok(Value::Null)),
    // Expressions are kept as text.
    ("~pg_get_expr", "text,oid;text,oid,bool", "text", |a| Ok(a.value(0).clone())),
    ("~pg_get_userbyid", "oid", "name", ask!("current_user")),
    ("?~format_type", "oid,int4", "text", format_type),
    ("?~pg_typeof", "any", "regtype", |a| Ok(Value::Int64(a.types[0].oid() as i64))),
    ("~to_regclass", "text", "regclass", ask!("to_regclass")),
    ("~to_regtype", "text", "regtype", ask!("to_regtype")),
    ("~to_regtypemod", "text", "int4", ask!("to_regtypemod")),
    ("~to_regproc", "text", "regproc", ask!("to_regproc")),
    ("~to_regnamespace", "text", "regnamespace", ask!("to_regnamespace")),
    ("~to_regrole", "text", "regrole", ask!("to_regrole")),
    ("~obj_description", "oid;oid,name", "text", ask!("obj_description")),
    ("~shobj_description", "oid,name", "text", |_| Ok(Value::Null)),
    ("~col_description", "oid,int4", "text", ask!("col_description")),
    ("~pg_encoding_to_char", "int4", "name", |a| text(if a.int(0)? == 6 { "UTF8" } else { "" })),
    ("~pg_char_to_encoding", "name", "int4", |a| Ok(Value::Int64(if a.text(0)?.starts_with("UTF") { 6 } else { -1 }))),
    ("~pg_client_encoding", "", "name", |_| text("UTF8")),
    ("~pg_relation_filenode", "regclass", "oid", |a| Ok(a.value(0).clone())),
    ("~pg_relation_is_publishable", "regclass", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_relation_is_updatable", "regclass,bool", "int4", |_| Ok(Value::Int64(28))),
    ("~pg_column_is_updatable", "regclass,int2,bool", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_partition_ancestors", "regclass", "regclass", |_| Ok(Value::Null)),
    ("~pg_stat_get_numscans", "oid", "int8", |_| Ok(Value::Int64(0))),
    ("~pg_tablespace_location", "oid", "text", |_| text("")),
    ("~pg_index_column_has_property", "regclass,int4,text", "bool", |a| {
        Ok(match a.text(2)? {
            "asc" | "nulls_last" | "orderable" | "returnable" | "search_array" | "search_nulls" => Value::Bool(true),
            "desc" | "nulls_first" | "distance_orderable" => Value::Bool(false),
            _ => Value::Null,
        })
    }),
    ("!pg_stat_reset", "", "void", |_| text("")),
    // Rights: the only user may do everything, but the object must exist.
    ("~has_table_privilege", "regclass,text;name,regclass,text;oid,regclass,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_any_column_privilege", "regclass,text;name,regclass,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_column_privilege", "regclass,text,text;regclass,int2,text;name,regclass,text,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_sequence_privilege", "regclass,text;name,regclass,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_schema_privilege", "text,text;oid,text;name,text,text;name,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_database_privilege", "text,text;oid,text;name,text,text;name,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_function_privilege", "text,text;oid,text;name,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_type_privilege", "text,text;oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_has_role", "name,text;oid,text;name,name,text;oid,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~row_security_active", "regclass", "bool", |_| Ok(Value::Bool(false))),
    ("~pg_table_is_visible", "oid", "bool", ask!("pg_table_is_visible")),
    ("~pg_type_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_function_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    // Others
    ("hashtext", "text", "int4", |a| Ok(Value::Int64(hash::postgres(a.text(0)?.as_bytes(), 0) as u32 as i32 as i64))),
    ("hashtextextended", "text,int8", "int8", |a| {
        Ok(Value::Int64(hash::postgres(a.text(0)?.as_bytes(), a.int(1)? as u64) as i64))
    }),
    ("?num_nulls", "variadic any", "int4", |a| Ok(Value::Int64((0..a.len()).filter(|i| a.is_null(*i)).count() as i64))),
    ("?num_nonnulls", "variadic any", "int4", |a| {
        Ok(Value::Int64((0..a.len()).filter(|i| !a.is_null(*i)).count() as i64))
    }),
    ("~pg_input_is_valid", "text,text", "bool", |a| {
        let name = a.text(1)?;
        let missing = || DovetailError::sql("42704", format!("type \"{name}\" does not exist"));
        let ty = SqlType::from_name(name).ok_or_else(missing)?;
        Ok(Value::Bool(crate::cast::parse(a.text(0)?, &ty, false, a.env).is_ok()))
    }),
    ("~pg_blocking_pids", "int4", "int4[]", |_| Ok(Array::default().into_value())),
];
