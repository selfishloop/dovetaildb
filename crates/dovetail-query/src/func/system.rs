//! Functions that ask the database or the session, most of them by name through [`Env::system`].

use dovetail_common::datetime::MICROS_PER_SECOND;
use dovetail_common::{Decimal, DovetailError, Result, SqlType, Value};

use super::{hash, Args, Def, SetDef};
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

/// A UUID with the time since 1582 in units of 100 nanoseconds and a random address.
fn uuid_v1(a: &Args) -> Value {
    let time = (a.env.unique_micros() as u64 * 10).wrapping_add(0x01B2_1DD2_1381_4000);
    let mut bytes = random_uuid(a, 1);
    bytes[..4].copy_from_slice(&(time as u32).to_be_bytes());
    bytes[4..6].copy_from_slice(&((time >> 32) as u16).to_be_bytes());
    bytes[6..8].copy_from_slice(&((time >> 48) as u16 & 0x0fff | 0x1000).to_be_bytes());
    // The mark of an address that is not one of a network card
    bytes[10] |= 1;
    Value::Uuid(bytes)
}

fn uuid_of_name(a: &Args, version: u8, hash: fn(&[u8]) -> Vec<u8>) -> Result<Value> {
    let digest = hash(&[&uuid(a)?[..], a.text(1)?.as_bytes()].concat());
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = bytes[6] & 0x0f | version << 4;
    bytes[8] = bytes[8] & 0x3f | 0x80;
    Ok(Value::Uuid(bytes))
}

/// `6ba7b810-9dad-11d1-80b4-00c04fd430c8` and its neighbours
fn uuid_space(last: u8) -> Value {
    Value::Uuid([0x6b, 0xa7, 0xb8, last, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8])
}

/// A hash with the length of its blocks.
fn crypto_hash(name: &str) -> Result<(fn(&[u8]) -> Vec<u8>, usize)> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "md5" => (|data| hash::md5(data).to_vec(), 64),
        "sha1" => (hash::sha1, 64),
        "sha224" => (hash::sha224, 64),
        "sha256" => (hash::sha256, 64),
        "sha384" => (hash::sha384, 128),
        "sha512" => (hash::sha512, 128),
        _ => return Err(DovetailError::sql("22023", format!("Cannot use \"{name}\": No such hash algorithm"))),
    })
}

fn hmac(data: &[u8], key: &[u8], name: &str) -> Result<Value> {
    let (hash, size) = crypto_hash(name)?;
    let mut key = if key.len() > size { hash(key) } else { key.to_vec() };
    key.resize(size, 0);
    let with = |pad: u8, data: &[u8]| hash(&key.iter().map(|b| b ^ pad).chain(data.iter().copied()).collect::<Vec<u8>>());
    Ok(Value::Blob(with(0x5c, &with(0x36, data))))
}

fn uuid(a: &Args) -> Result<[u8; 16]> {
    match *a.value(0) {
        Value::Uuid(u) => Ok(u),
        _ => Err(DovetailError::sql("XX000", "argument is not a uuid")),
    }
}

/// The column of a row that is given as `(a,"b c",)`.
fn field(a: &Args) -> Result<Value> {
    let (row, wanted) = (a.text(0)?, a.int(1)?);
    let mut rest = row.strip_prefix('(').unwrap_or(row).chars().peekable();
    for at in 0.. {
        let (mut value, mut quoted, mut any) = (String::new(), false, false);
        loop {
            match rest.next() {
                None => break,
                Some(',' | ')') if !quoted => break,
                // Twice within quotes, it is one of the value.
                Some('"') if quoted && rest.peek() == Some(&'"') => value.extend(rest.next()),
                Some('"') => (quoted, any) = (!quoted, true),
                Some('\\') => value.extend(rest.next()),
                Some(c) => value.push(c),
            }
        }
        if at == wanted {
            return if value.is_empty() && !any { Ok(Value::Null) } else { text(value) };
        }
        if rest.peek().is_none() {
            break;
        }
    }
    Ok(Value::Null)
}

/// The only user may do everything, but the names of the rights must be known.
fn table_right(a: &Args) -> Result<Value> {
    const RIGHTS: [&str; 8] = ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER", "MAINTAIN"];
    for one in a.text(a.types.len() - 1)?.split(',') {
        let right = one.trim().to_ascii_uppercase();
        if !RIGHTS.contains(&right.strip_suffix(" WITH GRANT OPTION").unwrap_or(&right).trim()) {
            return Err(DovetailError::sql("22023", format!("unrecognized privilege type: \"{}\"", one.trim())));
        }
    }
    Ok(Value::Bool(true))
}

fn format_type(a: &Args) -> Result<Value> {
    if a.is_null(0) {
        return Ok(Value::Null);
    }
    let typmod = if a.is_null(1) { -1 } else { a.int(1)? as i32 };
    let oid = a.int(0)?;
    match oid {
        0 => return text("-"),
        27 => return text("tid"),
        29 => return text("cid"),
        _ => {}
    }
    text(SqlType::from_oid(oid as i32, typmod).map_or_else(
        || Some(a.env.db.name_of(&SqlType::RegType, oid)).filter(|name| *name != oid.to_string()).unwrap_or("???".into()),
        |t| t.to_string(),
    ))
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

pub const SETS: &[SetDef] = &[("~pg_listening_channels", "", "pg_listening_channels text", |a, emit| {
    let Value::Array(names) = a.env.system("pg_listening_channels", &[])? else { return Ok(()) };
    for name in Array::read(&names, &SqlType::Text)?.items {
        if !emit(vec![name])? {
            break;
        }
    }
    Ok(())
})];

pub const FUNCTIONS: &[Def] = &[
    ("!gen_random_uuid", "", "uuid", |a| Ok(Value::Uuid(random_uuid(a, 4)))),
    ("!uuidv4", "", "uuid", |a| Ok(Value::Uuid(random_uuid(a, 4)))),
    ("!uuidv7", "", "uuid", |a| Ok(uuid_v7(a))),
    // The extension uuid-ossp
    ("!uuid_generate_v1", "", "uuid", |a| Ok(uuid_v1(a))),
    ("!uuid_generate_v1mc", "", "uuid", |a| Ok(uuid_v1(a))),
    ("!uuid_generate_v4", "", "uuid", |a| Ok(Value::Uuid(random_uuid(a, 4)))),
    ("uuid_generate_v3", "uuid,text", "uuid", |a| uuid_of_name(a, 3, |data| hash::md5(data).to_vec())),
    ("uuid_generate_v5", "uuid,text", "uuid", |a| uuid_of_name(a, 5, hash::sha1)),
    ("uuid_nil", "", "uuid", |_| Ok(Value::Uuid([0; 16]))),
    ("uuid_ns_dns", "", "uuid", |_| Ok(uuid_space(0x10))),
    ("uuid_ns_url", "", "uuid", |_| Ok(uuid_space(0x11))),
    ("uuid_ns_oid", "", "uuid", |_| Ok(uuid_space(0x12))),
    ("uuid_ns_x500", "", "uuid", |_| Ok(uuid_space(0x14))),
    // The extension pgcrypto
    ("digest", "text,text", "bytea", |a| crypto_hash(a.text(1)?).map(|h| Value::Blob(h.0(a.text(0).unwrap_or("").as_bytes())))),
    ("digest", "bytea,text", "bytea", |a| {
        let hash = crypto_hash(a.text(1)?)?.0;
        Ok(Value::Blob(hash(a.bytes(0)?)))
    }),
    ("hmac", "text,text,text", "bytea", |a| hmac(a.text(0)?.as_bytes(), a.text(1)?.as_bytes(), a.text(2)?)),
    ("hmac", "bytea,bytea,text", "bytea", |a| hmac(a.bytes(0)?, a.bytes(1)?, a.text(2)?)),
    ("!gen_random_bytes", "int4", "bytea", |a| {
        let len = a.int(0)?;
        if !(1..=1024).contains(&len) {
            return Err(DovetailError::sql("39000", "Length not in range"));
        }
        let mut bytes: Vec<u8> = (0..len.div_euclid(8) + 1).flat_map(|_| a.env.secure_random_bits().to_le_bytes()).collect();
        bytes.truncate(len as usize);
        Ok(Value::Blob(bytes))
    }),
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
    ("!?pg_notify", "text,text", "void", ask!("pg_notify")),
    ("!pg_notification_queue_usage", "", "float8", ask!("pg_notification_queue_usage")),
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
    ("~pg_get_expr", "pg_node_tree,oid;pg_node_tree,oid,bool", "text", ask!("pg_get_expr")),
    ("~pg_get_userbyid", "oid", "name", ask!("pg_get_userbyid")),
    ("__field", "text,int4", "text", field),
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
    ("~pg_client_encoding", "", "name", |a| a.env.system("current_setting", &[Value::Text("client_encoding".into())])),
    ("~pg_relation_filenode", "regclass", "oid", |a| Ok(a.value(0).clone())),
    ("~pg_relation_is_publishable", "regclass", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_relation_is_updatable", "regclass,bool", "int4", ask!("pg_relation_is_updatable")),
    ("~pg_column_is_updatable", "regclass,int2,bool", "bool", ask!("pg_column_is_updatable")),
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
    ("~has_table_privilege", "regclass,text;name,regclass,text;oid,regclass,text", "bool", table_right),
    ("~has_any_column_privilege", "regclass,text;name,regclass,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_column_privilege", "regclass,text,text;regclass,int2,text;name,regclass,text,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_sequence_privilege", "regclass,text;name,regclass,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_schema_privilege", "text,text;oid,text;name,text,text;name,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_database_privilege", "text,text;oid,text;name,text,text;name,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_function_privilege", "text,text;oid,text;name,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~has_type_privilege", "text,text;oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_has_role", "name,text;oid,text;name,name,text;oid,oid,text", "bool", |_| Ok(Value::Bool(true))),
    ("~row_security_active", "regclass", "bool", |_| Ok(Value::Bool(false))),
    // These only have what comes with the database, all of it in `pg_catalog`.
    ("~pg_operator_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_opclass_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_opfamily_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_collation_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_conversion_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_statistics_obj_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_ts_config_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_ts_dict_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_ts_parser_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_ts_template_is_visible", "oid", "bool", |_| Ok(Value::Bool(true))),
    ("~pg_get_statisticsobjdef_columns", "oid", "text", |_| Ok(Value::Null)),
    ("getdatabaseencoding", "", "name", |_| text("UTF8")),
    ("!pg_tablespace_size", "name;oid", "int8", ask!("pg_database_size")),
    ("!pg_sequence_last_value", "regclass", "int8", ask!("pg_sequence_last_value")),
    ("~pg_table_is_visible", "oid", "bool", ask!("pg_table_is_visible")),
    ("~pg_type_is_visible", "oid", "bool", ask!("pg_type_is_visible")),
    ("~pg_function_is_visible", "oid", "bool", ask!("pg_function_is_visible")),
    ("~pg_input_is_valid", "text,text", "bool", ask!("pg_input_is_valid")),
    // Others
    ("hashtext", "text", "int4", |a| Ok(Value::Int64(hash::postgres(a.text(0)?.as_bytes(), 0) as u32 as i32 as i64))),
    ("hashtextextended", "text,int8", "int8", |a| {
        Ok(Value::Int64(hash::postgres(a.text(0)?.as_bytes(), a.int(1)? as u64) as i64))
    }),
    ("?num_nulls", "variadic any", "int4", |a| Ok(Value::Int64((0..a.len()).filter(|i| a.is_null(*i)).count() as i64))),
    ("?num_nonnulls", "variadic any", "int4", |a| {
        Ok(Value::Int64((0..a.len()).filter(|i| !a.is_null(*i)).count() as i64))
    }),
    ("~pg_blocking_pids", "int4", "int4[]", |_| Ok(Array::default().into_value())),
];
